//! Access tokens of the MCP server, stored in the `mcp` section of integrations.json.
//! Only the SHA-256 of a token is kept: they are 256 random bits, so a slow password hash adds nothing.
use crate::config::integrations;
use anyhow::{bail, ensure, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::{LazyLock, Mutex}};

const SECTION: &str = "mcp";
const PREFIX: &str = "sbmcp_";
const MAX_NAME_LENGTH: usize = 60;

/// What a token may do. Ordered: every profile includes the ones before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Profile { ReadOnly, Standard, FullAccess }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Token {
    pub id: String,
    pub name: String,
    pub profile: Profile,
    hash: String,
    created_at: String,
}

/// When each token was last used since the start, by id.
static LAST_USED: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn last_used() -> std::sync::MutexGuard<'static, HashMap<String, String>> { LAST_USED.lock().unwrap_or_else(|error| error.into_inner()) }

fn now() -> String { chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true) }

fn hex(bytes: &[u8]) -> String { bytes.iter().map(|byte| format!("{byte:02x}")).collect() }

fn hash(secret: &str) -> String { hex(&Sha256::digest(secret.as_bytes())) }

/// Entries that do not parse (such as an unknown profile) grant nothing.
fn parse(section: &Value) -> Vec<Token> {
    section["tokens"].as_array().into_iter().flatten().filter_map(|entry| serde_json::from_value(entry.clone()).ok()).collect()
}

async fn stored() -> Result<Vec<Token>> { Ok(parse(&integrations::read().await?[SECTION])) }

/// The token `secret` belongs to. Read from disk every time, so revoking works at once.
pub async fn verify(secret: &str) -> Result<Option<Token>> {
    let hash = hash(secret);
    let token = stored().await?.into_iter().find(|token| token.hash == hash);
    if let Some(token) = &token { last_used().insert(token.id.clone(), now()); }
    Ok(token)
}

/// The current profile of the token with this (unique) name.
pub async fn profile_of(name: &str) -> Result<Option<Profile>> {
    Ok(stored().await?.into_iter().find(|token| token.name == name).map(|token| token.profile))
}

/// The tokens for the panel, without their hashes.
pub async fn list() -> Result<Vec<Value>> {
    let tokens = stored().await?;
    let used = last_used();
    Ok(tokens.into_iter().map(|token| json!({"id": token.id, "name": token.name, "profile": token.profile, "created_at": token.created_at, "last_used": used.get(&token.id)})).collect())
}

/// Creates a token and answers its secret, which cannot be read again later.
pub async fn create(name: &str, profile: Profile) -> Result<String> {
    let name = name.trim().to_owned();
    ensure!(!name.is_empty(), "token name is required");
    ensure!(name.chars().count() <= MAX_NAME_LENGTH && !name.chars().any(char::is_control), "token name is too long or contains control characters");
    let secret = format!("{PREFIX}{}", hex(&rand::random::<[u8; 32]>()));
    let token = serde_json::to_value(Token { id: uuid::Uuid::new_v4().to_string(), name: name.clone(), profile, hash: hash(&secret), created_at: now() })?;
    let mut created = false;
    integrations::update(|document| {
        // The log names tokens, so names are unique.
        if parse(document.get(SECTION).unwrap_or(&Value::Null)).iter().any(|other| other.name == name) { return false; }
        let section = document.entry(SECTION).or_insert_with(|| json!({}));
        if !section["tokens"].is_array() { *section = json!({"tokens": []}); }
        if let Some(tokens) = section["tokens"].as_array_mut() { tokens.push(token); created = true; }
        created
    }).await?;
    if !created { bail!("a token with this name already exists"); }
    Ok(secret)
}

/// Changes what an existing token may do; it applies from the next request on.
pub async fn set_profile(id: &str, profile: Profile) -> Result<()> {
    let profile = serde_json::to_value(profile)?;
    let mut found = false;
    integrations::update(|document| {
        let tokens = document.get_mut(SECTION).and_then(|section| section["tokens"].as_array_mut());
        let Some(token) = tokens.into_iter().flatten().find(|token| token["id"] == id) else { return false };
        found = true;
        let changed = token["profile"] != profile;
        token["profile"] = profile;
        changed
    }).await?;
    ensure!(found, "token not found");
    Ok(())
}

pub async fn revoke(id: &str) -> Result<()> {
    let mut revoked = false;
    integrations::update(|document| {
        if let Some(tokens) = document.get_mut(SECTION).and_then(|section| section["tokens"].as_array_mut()) {
            let before = tokens.len();
            tokens.retain(|token| token["id"] != id);
            revoked = tokens.len() != before;
        }
        revoked
    }).await?;
    ensure!(revoked, "token not found");
    last_used().remove(id);
    Ok(())
}
