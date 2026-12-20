//! ~/.config/streambot/integrations.json (TS IntegrationsHelper storage).
//!
//! Read straight from disk (the file is small and also written by
//! `twitch::auth`), modified under a process-wide lock and replaced atomically.
//! Domain modules own their typed accessors on top of `read`/`update`.
use super::file::config_root;
use serde_json::{Map, Value};
use std::path::PathBuf;
use tokio::sync::Mutex;

static LOCK: Mutex<()> = Mutex::const_new(());

/// Tests that replace the document path run one after the other.
#[cfg(test)]
pub static TEST_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// The tests point this at a temp file: the real document holds the owner's secrets.
#[cfg(test)]
pub static TEST_PATH: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

pub fn path() -> PathBuf {
    #[cfg(test)]
    if let Some(path) = TEST_PATH.lock().unwrap_or_else(|e| e.into_inner()).clone() { return path; }
    config_root().join("integrations.json")
}

async fn read_unlocked() -> anyhow::Result<Value> {
    match tokio::fs::read_to_string(path()).await {
        Ok(content) if content.trim().is_empty() => Ok(Value::Object(Map::new())),
        Ok(content) => {
            let value: Value = serde_json::from_str(&content)?;
            anyhow::ensure!(value.is_object(), "integrations.json root is not an object");
            Ok(value)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Value::Object(Map::new())),
        Err(error) => Err(error.into()),
    }
}

async fn write_unlocked(value: &Value) -> anyhow::Result<()> {
    let path = path();
    if let Some(parent) = path.parent() { tokio::fs::create_dir_all(parent).await?; }
    let temp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    tokio::fs::write(&temp, serde_json::to_vec_pretty(value)?).await?;
    if let Err(error) = tokio::fs::rename(&temp, &path).await {
        let _ = tokio::fs::remove_file(&temp).await;
        return Err(error.into());
    }
    Ok(())
}

/// The whole document (an object; `{}` when the file is missing).
pub async fn read() -> anyhow::Result<Value> { read_unlocked().await }

/// One top-level section such as `obs` or `cloud`; `Null` when missing.
pub async fn section(name: &str) -> Value {
    read().await.ok().and_then(|doc| doc.get(name).cloned()).unwrap_or(Value::Null)
}

/// Locked read-modify-write. The closure returns whether it changed anything;
/// the file is only written when it did. Returns the closure's document.
pub async fn update(change: impl FnOnce(&mut Map<String, Value>) -> bool) -> anyhow::Result<Value> {
    let _guard = LOCK.lock().await;
    let mut doc = read_unlocked().await?;
    let Value::Object(map) = &mut doc else { anyhow::bail!("integrations.json root is not an object") };
    if change(map) {
        write_unlocked(&doc).await?;
    }
    Ok(doc)
}

/// Replaces (or with `Null`, removes) one top-level section.
pub async fn set_section(name: &str, value: Value) -> anyhow::Result<()> {
    update(|doc| {
        let changed = doc.get(name) != Some(&value);
        if value.is_null() { doc.remove(name); } else { doc.insert(name.to_owned(), value); }
        changed
    }).await.map(|_| ())
}
