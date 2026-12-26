//! User variables (TS VariableHelper).
//!
//! Values live in memory and in the cache under `variable:<key>`; persistent
//! ("static") variables are additionally stored in streambot-static-variables.json.
use crate::{abstracts::api::{api_error, FnApi}, cache::try_get_cache, config::file::config_root, interactions::history::track_variable, internal::log, server::{apis::register, registry}};
use serde_json::{json, Map, Value};
use std::{collections::BTreeSet, path::PathBuf, sync::{OnceLock, RwLock}};
use tokio::sync::Mutex;

const STATIC_FILE: &str = "streambot-static-variables.json";
const CACHE_PREFIX: &str = "variable:";

static MEMORY: OnceLock<RwLock<Map<String, Value>>> = OnceLock::new();
// Serializes read/modify/write of the static variables file.
static FILE_LOCK: Mutex<()> = Mutex::const_new(());

fn memory() -> &'static RwLock<Map<String, Value>> { MEMORY.get_or_init(|| RwLock::new(Map::new())) }
fn static_path() -> PathBuf { config_root().join(STATIC_FILE) }

async fn read_static() -> Map<String, Value> {
    let path = static_path();
    match tokio::fs::read_to_string(&path).await {
        Ok(content) => match serde_json::from_str::<Value>(&content) {
            Ok(Value::Object(map)) => map,
            _ => { log::warn(&format!("static variable file is invalid: {}", path.display())); Map::new() }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Map::new(),
        Err(error) => { log::warn(&format!("failed to read static variables: {error}")); Map::new() }
    }
}

async fn write_static(values: &Map<String, Value>) -> std::io::Result<()> {
    let path = static_path();
    if let Some(parent) = path.parent() { tokio::fs::create_dir_all(parent).await?; }
    let temp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    tokio::fs::write(&temp, serde_json::to_vec_pretty(values)?).await?;
    tokio::fs::rename(&temp, &path).await
}

pub async fn init() {
    let values = read_static().await;
    log::regular(&format!("load {} static variables", values.len()));
    *memory().write().unwrap_or_else(|e| e.into_inner()) = values.clone();
    if let Some(cache) = try_get_cache() {
        for (key, value) in values {
            if let Err(error) = cache.set(&format!("{CACHE_PREFIX}{key}"), value).await {
                log::warn(&format!("failed to cache variable {key}: {error}"));
            }
        }
    }
    log::success("loaded static variables");
}

/// Synchronous copy of the in-memory variables (TS `getCachedVariables`).
pub fn cached() -> Map<String, Value> { memory().read().unwrap_or_else(|e| e.into_inner()).clone() }

pub async fn get(key: &str) -> Option<Value> {
    if let Some(cache) = try_get_cache() {
        if let Ok(Some(value)) = cache.get(&format!("{CACHE_PREFIX}{key}")).await {
            memory().write().unwrap_or_else(|e| e.into_inner()).insert(key.to_owned(), value.clone());
            return Some(value);
        }
    }
    memory().read().unwrap_or_else(|e| e.into_inner()).get(key).cloned()
}

pub async fn set(key: &str, value: Value, to_file: bool) -> anyhow::Result<()> {
    if value.is_null() {
        log::warn(&format!("skip setting variable {key}: value is null"));
        return Ok(());
    }
    memory().write().unwrap_or_else(|e| e.into_inner()).insert(key.to_owned(), value.clone());
    if let Some(cache) = try_get_cache() {
        cache.set(&format!("{CACHE_PREFIX}{key}"), value.clone()).await.map_err(|e| anyhow::anyhow!(e))?;
    }
    if to_file {
        let _guard = FILE_LOCK.lock().await;
        let mut values = read_static().await;
        values.insert(key.to_owned(), value);
        write_static(&values).await?;
    }
    emit_update().await;
    Ok(())
}

pub async fn delete(key: &str, from_file: bool) -> anyhow::Result<()> {
    memory().write().unwrap_or_else(|e| e.into_inner()).remove(key);
    if let Some(cache) = try_get_cache() {
        cache.delete(&format!("{CACHE_PREFIX}{key}")).await.map_err(|e| anyhow::anyhow!(e))?;
    }
    if from_file {
        let _guard = FILE_LOCK.lock().await;
        let mut values = read_static().await;
        values.remove(key);
        write_static(&values).await?;
    }
    emit_update().await;
    Ok(())
}

/// Whether the variable is in the file of persistent variables.
pub async fn is_persistent(key: &str) -> bool { read_static().await.contains_key(key) }

/// Puts an earlier state back: the value (`None`: the variable did not exist) and whether it was persistent.
pub async fn restore(key: &str, value: Option<Value>, persistent: bool) -> anyhow::Result<()> {
    let Some(value) = value else { return delete(key, true).await };
    if !persistent {
        let _guard = FILE_LOCK.lock().await;
        let mut values = read_static().await;
        if values.shift_remove(key).is_some() { write_static(&values).await?; }
    }
    set(key, value, persistent).await
}

pub async fn list() -> Vec<String> {
    let mut keys: BTreeSet<String> = memory().read().unwrap_or_else(|e| e.into_inner()).keys().cloned().collect();
    if let Some(cache) = try_get_cache() {
        match cache.keys(CACHE_PREFIX).await {
            Ok(cached) => keys.extend(cached.into_iter().filter_map(|key| key.strip_prefix(CACHE_PREFIX).map(str::to_owned))),
            Err(error) => log::warn(&format!("failed to list cached variables: {error}")),
        }
    }
    keys.into_iter().collect()
}

pub async fn all() -> Map<String, Value> {
    let mut values = Map::new();
    for key in list().await {
        if let Some(value) = get(&key).await { values.insert(key, value); }
    }
    values
}

pub async fn update_payload() -> Value {
    let persistent: BTreeSet<String> = read_static().await.keys().cloned().collect();
    json!({"values": all().await, "persistent_keys": persistent})
}

pub async fn emit_update() {
    registry::notify("notify_variables_update", update_payload().await);
}

fn key_of(data: &Value) -> Option<String> {
    data.get("key").and_then(Value::as_str).filter(|key| !key.is_empty()).map(str::to_owned)
}

fn flag(data: &Value, snake: &str, camel: &str) -> bool {
    data.get(snake) == Some(&Value::Bool(true)) || data.get(camel) == Some(&Value::Bool(true))
}

pub fn register_apis() -> Result<(), String> {
    register(FnApi::post("variables/get", "variables_get", |data| async move {
        let Some(key) = key_of(&data) else { return api_error("variable key missing") };
        json!({"key": key, "value": get(&key).await})
    }))?;
    register(FnApi::post("variables/set", "variables_set", |data| async move {
        let Some(key) = key_of(&data) else { return api_error("variable key missing") };
        let Some(value) = data.get("value").cloned() else { return api_error("variable value missing") };
        let to_file = flag(&data, "to_file", "toFile");
        match track_variable(&key, "admin panel", None, set(&key, value.clone(), to_file)).await {
            Ok(()) => json!({"key": key, "value": value, "to_file": to_file}),
            Err(error) => api_error(error),
        }
    }))?;
    register(FnApi::post("variables/delete", "variables_delete", |data| async move {
        let Some(key) = key_of(&data) else { return api_error("variable key missing") };
        // TS used `!!data.fromFile` here (any truthy value).
        let from_file = data.get("fromFile").is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false)))
            || flag(&data, "from_file", "fromFile");
        match track_variable(&key, "admin panel", None, delete(&key, from_file)).await {
            Ok(()) => json!({"success": true, "key": key}),
            Err(error) => api_error(error),
        }
    }))?;
    register(FnApi::post("variables/list", "variables_list", |_| async { json!({"keys": list().await}) }))?;
    Ok(())
}
