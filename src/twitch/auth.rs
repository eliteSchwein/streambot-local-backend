use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use reqwest::Client as HttpClient;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthKind { Control, Message }
impl AuthKind { pub fn as_str(self) -> &'static str { match self { Self::Control => "control", Self::Message => "message" } } }

// Preserve camelCase fields saved by Twurple and tolerate OAuth snake_case aliases.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StoredToken {
    #[serde(rename = "accessToken", alias = "access_token", default)] pub access_token: String,
    #[serde(rename = "refreshToken", alias = "refresh_token", default)] pub refresh_token: String,
    #[serde(rename = "expiresIn", alias = "expires_in", default)] pub expires_in: Option<u64>,
    #[serde(rename = "obtainmentTimestamp", alias = "obtainment_timestamp", default)] pub obtainment_timestamp: Option<u64>,
    #[serde(default)] pub scope: Vec<String>,
    #[serde(rename = "userId", alias = "user_id", default)] pub user_id: Option<String>,
    #[serde(default)] pub login: Option<String>,
    #[serde(rename = "clientId", alias = "client_id", default)] pub client_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TwitchAuth {
    path: PathBuf,
    pub client_id: String,
    pub client_secret: String,
    pub cloud_url: String,
}

impl TwitchAuth {
    pub fn new(config: &crate::config::TwitchConfig, cloud: &crate::config::CloudConfig) -> Self {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
        Self { path: home.join(".config/streambot/integrations.json"), client_id: config.client_id.clone(), client_secret: config.client_secret.clone(), cloud_url: cloud.url.trim_end_matches('/').to_owned() }
    }
    pub async fn load(&mut self) -> Result<()> {
        let contents = match tokio::fs::read_to_string(&self.path).await {
            Ok(v) => v,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let doc: Value = serde_json::from_str(&contents).with_context(|| format!("invalid {}", self.path.display()))?;
        let twitch = &doc["twitch"];
        // Prefer explicitly configured credentials, otherwise use the client ID
        // embedded in cloud-issued OAuth tokens (Twurple integrations.json format).
        fn first_nonempty<'a>(values: &[Option<&'a str>]) -> Option<&'a str> {
            values.iter().flatten().copied().find(|value| !value.trim().is_empty())
        }
        if let Some(id) = first_nonempty(&[
            twitch["client_id"].as_str(),
            twitch["clientId"].as_str(),
            twitch["control"]["clientId"].as_str(),
            twitch["control"]["client_id"].as_str(),
            twitch["message"]["clientId"].as_str(),
            twitch["message"]["client_id"].as_str(),
        ]) {
            // An explicit [twitch] .env client_id wins; otherwise the cloud token supplies it.
            if self.client_id.trim().is_empty() {
                self.client_id = id.to_owned();
            }
        }
        if let Some(secret) = twitch["client_secret"].as_str().or_else(|| twitch["clientSecret"].as_str()) { if !secret.is_empty() { self.client_secret = secret.into(); } }
        Ok(())
    }
    pub async fn token(&self, kind: AuthKind) -> Result<Option<StoredToken>> {
        let contents = match tokio::fs::read_to_string(&self.path).await {
            Ok(v) => v,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let doc: Value = serde_json::from_str(&contents)?;
        let Some(raw) = doc.get("twitch").and_then(|v| v.get(kind.as_str())) else { return Ok(None) };
        let token: StoredToken = serde_json::from_value(raw.clone())?;
        Ok((!token.access_token.is_empty()).then_some(token))
    }
    pub fn require_client_id(&self) -> Result<&str> {
        if self.client_id.is_empty() { bail!("Twitch client ID is missing (integrations.json or [twitch] in .env)") }
        Ok(&self.client_id)
    }
    /// The cloud broker initiates Twitch OAuth; this backend never receives an OAuth client secret.
    pub fn cloud_auth_url(&self, kind: AuthKind, callback_url: &str) -> Result<String> {
        let path = match kind { AuthKind::Control => "/auth/bot", AuthKind::Message => "/auth/message-bot" };
        let mut url = reqwest::Url::parse(&format!("{}{path}", self.cloud_url))?;
        url.query_pairs_mut().append_pair("return_url", callback_url);
        Ok(url.to_string())
    }

    /// Redeem a short-lived exchange code issued by StreamDing Cloud.
    /// The broker is authoritative; the locally stored token is just the resulting credential.
    pub async fn exchange_code(&self, kind: AuthKind, code: &str) -> Result<StoredToken> {
        let url = format!("{}/api/v1/twitch/exchange", self.cloud_url);
        let response = HttpClient::builder().timeout(std::time::Duration::from_secs(15)).build()?
            .post(url).json(&json!({"code": code})).send().await?;
        let status = response.status();
        let body: Value = response.json().await?;
        if !status.is_success() { bail!("Cloud exchange failed (HTTP {status})") }
        let root = body.get("data").unwrap_or(&body);
        let raw = root.get("token").or_else(|| root.get("twitch")).unwrap_or(root);
        let mut token: StoredToken = serde_json::from_value(raw.clone()).context("invalid cloud Twitch token")?;
        if token.access_token.is_empty() { bail!("cloud exchange returned no access token") }
        if token.client_id.as_deref().unwrap_or("").is_empty() {
            token.client_id = root.get("clientId").or_else(||root.get("client_id")).and_then(Value::as_str).map(str::to_owned);
        }
        if token.client_id.as_deref().unwrap_or("").is_empty() { token.client_id = Some(self.require_client_id()?.to_owned()); }
        // Cloud may provide an access token without user identity; resolve it via Twitch validate.
        if token.user_id.as_deref().unwrap_or("").is_empty() {
            let res = HttpClient::new().get("https://id.twitch.tv/oauth2/validate")
                .header("Authorization", format!("OAuth {}", token.access_token)).send().await?;
            if !res.status().is_success() { bail!("could not validate cloud-issued Twitch token") }
            let validation: Value = res.json().await?;
            token.user_id = validation["user_id"].as_str().map(str::to_owned);
            token.login = token.login.or_else(|| validation["login"].as_str().map(str::to_owned));
        }
        self.store_token(kind, &token).await?;
        Ok(token)
    }

    pub async fn store_token(&self, kind: AuthKind, token: &StoredToken) -> Result<()> {
        let contents = match tokio::fs::read_to_string(&self.path).await {
            Ok(v) => v,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => "{}".into(),
            Err(e) => return Err(e.into()),
        };
        let mut doc: Value = serde_json::from_str(&contents)?;
        if !doc.is_object() { bail!("integrations.json root is not an object") }
        if doc.get("twitch").is_none_or(Value::is_null) { doc["twitch"] = json!({}); }
        doc["twitch"][kind.as_str()] = serde_json::to_value(token)?;
        if let Some(parent) = self.path.parent() { tokio::fs::create_dir_all(parent).await?; }
        // Persist atomically and avoid leaving partial JSON behind after interruption.
        let tmp = self.path.with_extension(format!("json.{}.tmp", std::process::id()));
        tokio::fs::write(&tmp, serde_json::to_vec_pretty(&doc)?).await?;
        if let Err(e) = tokio::fs::rename(&tmp, &self.path).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e.into());
        }
        Ok(())
    }

    /// TS `RefreshingAuthProvider` is only used when a client secret is configured;
    /// without one the stored token is used as is (re-authorize through the cloud broker).
    pub fn can_refresh(&self) -> bool { !self.client_secret.trim().is_empty() }

    /// The stored token, refreshed first if it has expired and refreshing is possible.
    pub async fn usable_token(&self, kind: AuthKind) -> Result<Option<StoredToken>> {
        let Some(token) = self.token(kind).await? else { return Ok(None) };
        if self.can_refresh() && is_expired(&token, now_ms()) {
            crate::internal::log::info(&format!("Twitch {} token expired; refreshing", kind.as_str()));
            return self.refresh(kind, &token).await.map(Some);
        }
        Ok(Some(token))
    }

    /// Redeems the refresh token (`grant_type=refresh_token`) and stores the result in
    /// integrations.json (TS `provider.onRefresh` -> `writeToken`: the user id/login are kept).
    pub async fn refresh(&self, kind: AuthKind, token: &StoredToken) -> Result<StoredToken> {
        if !self.can_refresh() { bail!("Twitch {} token cannot be refreshed without a client_secret", kind.as_str()) }
        if token.refresh_token.is_empty() { bail!("Twitch {} auth has no refresh token", kind.as_str()) }
        let client_id = token.client_id.as_deref().filter(|id| !id.is_empty()).unwrap_or(&self.client_id);
        let response = HttpClient::builder().timeout(std::time::Duration::from_secs(15)).build()?
            .post(token_url())
            .form(&[("grant_type", "refresh_token"), ("refresh_token", token.refresh_token.as_str()),
                    ("client_id", client_id), ("client_secret", self.client_secret.as_str())])
            .send().await?;
        let status = response.status();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            bail!("Twitch token refresh HTTP {status}: {}", body["message"].as_str().unwrap_or("refresh failed"));
        }
        let refreshed = apply_refresh(token, &body, client_id, now_ms())?;
        let (stored, name) = (serde_json::to_value(&refreshed)?, kind.as_str());
        crate::config::integrations::update(|root| {
            let twitch = root.entry("twitch").or_insert_with(|| json!({}));
            if !twitch.is_object() { *twitch = json!({}); }
            // Merge so fields this struct does not model survive.
            let target = twitch[name].take();
            let mut merged = target.as_object().cloned().unwrap_or_default();
            if let Value::Object(fields) = stored { merged.extend(fields); }
            twitch[name] = Value::Object(merged);
            true
        }).await?;
        crate::internal::log::success(&format!("Twitch {} token refreshed", kind.as_str()));
        Ok(refreshed)
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// `STREAMBOT_TWITCH_TOKEN_URL` is a test hook; production always uses Twitch.
fn token_url() -> String {
    std::env::var("STREAMBOT_TWITCH_TOKEN_URL").ok().filter(|url| !url.trim().is_empty())
        .unwrap_or_else(|| "https://id.twitch.tv/oauth2/token".to_owned())
}

/// Twurple: a token with no (or zero) `expiresIn` never expires.
pub fn is_expired(token: &StoredToken, now_ms: u64) -> bool {
    match (token.expires_in, token.obtainment_timestamp) {
        (Some(expires_in), Some(obtained)) if expires_in > 0 => obtained + expires_in * 1000 <= now_ms,
        _ => false,
    }
}

/// The stored token after a successful refresh response; identity fields carry over.
fn apply_refresh(old: &StoredToken, response: &Value, client_id: &str, now_ms: u64) -> Result<StoredToken> {
    let access_token = response["access_token"].as_str().filter(|t| !t.is_empty()).context("refresh response has no access token")?;
    Ok(StoredToken {
        access_token: access_token.to_owned(),
        refresh_token: response["refresh_token"].as_str().filter(|t| !t.is_empty()).unwrap_or(&old.refresh_token).to_owned(),
        expires_in: response["expires_in"].as_u64().or(old.expires_in),
        obtainment_timestamp: Some(now_ms),
        scope: response["scope"].as_array()
            .map(|scopes| scopes.iter().filter_map(|s| s.as_str().map(str::to_owned)).collect())
            .unwrap_or_else(|| old.scope.clone()),
        user_id: old.user_id.clone(),
        login: old.login.clone(),
        client_id: Some(client_id.to_owned()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(expires_in: Option<u64>, obtained: Option<u64>) -> StoredToken {
        StoredToken { access_token: "old".into(), refresh_token: "r".into(), expires_in, obtainment_timestamp: obtained,
            scope: vec!["a".into()], user_id: Some("7".into()), login: Some("me".into()), client_id: None }
    }

    #[test]
    fn expiry_follows_twurple() {
        assert!(!is_expired(&token(Some(100), Some(1_000)), 100_999));
        assert!(is_expired(&token(Some(100), Some(1_000)), 101_000));
        assert!(!is_expired(&token(Some(0), Some(1)), u64::MAX), "expiresIn 0 never expires");
        assert!(!is_expired(&token(None, None), u64::MAX));
    }

    #[test]
    fn refresh_keeps_identity_and_replaces_credentials() {
        let response = json!({"access_token": "new", "refresh_token": "r2", "expires_in": 14000, "scope": ["b", "c"]});
        let refreshed = apply_refresh(&token(Some(1), Some(1)), &response, "cid", 5_000).unwrap();
        assert_eq!((refreshed.access_token.as_str(), refreshed.refresh_token.as_str()), ("new", "r2"));
        assert_eq!((refreshed.expires_in, refreshed.obtainment_timestamp), (Some(14000), Some(5_000)));
        assert_eq!((refreshed.scope, refreshed.user_id, refreshed.login, refreshed.client_id),
            (vec!["b".to_owned(), "c".to_owned()], Some("7".into()), Some("me".into()), Some("cid".into())));
        assert!(apply_refresh(&token(None, None), &json!({}), "cid", 1).is_err());
    }

    #[test]
    fn missing_refresh_fields_fall_back_to_the_old_token() {
        let refreshed = apply_refresh(&token(Some(9), Some(1)), &json!({"access_token": "new"}), "cid", 2).unwrap();
        assert_eq!((refreshed.refresh_token.as_str(), refreshed.expires_in, refreshed.scope), ("r", Some(9), vec!["a".to_owned()]));
    }

    #[test]
    fn refresh_requires_a_client_secret() {
        let auth = TwitchAuth { path: "x".into(), client_id: "c".into(), client_secret: " ".into(), cloud_url: String::new() };
        assert!(!auth.can_refresh());
    }
}
