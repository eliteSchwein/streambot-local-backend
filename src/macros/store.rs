//! Loaded macro definitions (TS MacroHelper `loadMacros` / lookups).
//! File management (list/edit/move/upload) builds on top of this.
use crate::{config::file::get_config_files, internal::log, server::registry};
use serde_json::{json, Map, Value};
use std::{collections::BTreeMap, path::{Path, PathBuf}, sync::{OnceLock, RwLock}};

pub const MACRO_FOLDER: &str = "macros";

static MACROS: OnceLock<RwLock<BTreeMap<String, Value>>> = OnceLock::new();

fn macros() -> &'static RwLock<BTreeMap<String, Value>> { MACROS.get_or_init(Default::default) }

pub fn file_stem(path: &Path) -> String {
    path.file_stem().and_then(|stem| stem.to_str()).unwrap_or_default().to_owned()
}

/// Path relative to the macro folder, with forward slashes.
pub fn relative_macro_path(path: &Path) -> String {
    path.strip_prefix(MACRO_FOLDER).unwrap_or(path).to_string_lossy().replace('\\', "/")
}

/// TS `normalizeMacroConfig`.
pub fn normalize(config: &Value, name: &str, path: &Path) -> Value {
    let mut result = match config { Value::Object(map) => map.clone(), _ => Map::new() };
    let hidden = config.get("hide_from_cloud") == Some(&Value::Bool(true)) || config.get("hideFromCloud") == Some(&Value::Bool(true));
    result.insert("name".into(), Value::String(name.to_owned()));
    result.insert("description".into(), Value::String(match config.get("description") {
        None | Some(Value::Null) => String::new(),
        Some(value) => super::template::to_js_string(value),
    }));
    result.insert("hide_from_cloud".into(), Value::Bool(hidden));
    let tasks = config.get("tasks").filter(|tasks| !tasks.is_null()).cloned().unwrap_or(json!([]));
    result.insert("tasks".into(), tasks);
    result.insert("file".into(), Value::String(relative_macro_path(path)));
    Value::Object(result)
}

/// Reads one macro file (relative to the config root) and returns `(name, normalized)`.
pub async fn read_macro(relative: &Path) -> anyhow::Result<(String, Value)> {
    let config = get_config_files().read_config(relative).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    let name = config.get("name").and_then(Value::as_str).filter(|name| !name.is_empty())
        .map(str::to_owned).unwrap_or_else(|| file_stem(relative));
    let normalized = normalize(&config, &name, relative);
    Ok((name, normalized))
}

pub async fn macro_files() -> Vec<PathBuf> {
    match get_config_files().walk_configs(MACRO_FOLDER).await {
        Ok(files) => files,
        Err(error) => { log::warn(&format!("failed to list macros: {error}")); Vec::new() }
    }
}

/// (Re)loads every macro file and publishes `notify_macro_update`.
pub async fn load() {
    log::regular("load macros");
    let _ = tokio::fs::create_dir_all(get_config_files().root().join(MACRO_FOLDER)).await;
    let mut loaded = BTreeMap::new();
    for file in macro_files().await {
        match read_macro(&file).await {
            Ok((name, config)) => { loaded.insert(name, config); }
            Err(error) => log::warn(&format!("failed to load macro file {}: {error}", file.display())),
        }
    }
    log::success(&format!("loaded {} macros", loaded.len()));
    *macros().write().unwrap_or_else(|e| e.into_inner()) = loaded;
    notify();
}

pub fn notify() {
    registry::notify("notify_macro_update", json!({"macros": all()}));
}

pub fn all() -> Map<String, Value> {
    macros().read().unwrap_or_else(|e| e.into_inner()).iter().map(|(k, v)| (k.clone(), v.clone())).collect()
}

pub fn get(name: &str) -> Option<Value> {
    macros().read().unwrap_or_else(|e| e.into_inner()).get(name).cloned()
}

pub fn is_present(name: &str) -> bool {
    !name.is_empty() && macros().read().unwrap_or_else(|e| e.into_inner()).contains_key(name)
}

pub fn has_tasks(name: &str) -> bool {
    get(name).and_then(|config| config.get("tasks").and_then(Value::as_array).map(|tasks| !tasks.is_empty())).unwrap_or(false)
}

pub fn insert(name: String, config: Value) {
    macros().write().unwrap_or_else(|e| e.into_inner()).insert(name, config);
}

pub fn remove(name: &str) -> Option<Value> {
    macros().write().unwrap_or_else(|e| e.into_inner()).remove(name)
}

/// Finds a macro file whose `name:` or file stem matches.
pub async fn find_file(name: &str) -> Option<PathBuf> {
    for file in macro_files().await {
        if file_stem(&file) == name { return Some(file); }
        if let Ok((macro_name, _)) = read_macro(&file).await {
            if macro_name == name { return Some(file); }
        }
    }
    None
}

/// Loaded macro, or one created on disk after the last load.
pub async fn get_or_load(name: &str) -> Option<Value> {
    if name.is_empty() { return None; }
    if let Some(config) = get(name) { return Some(config); }
    let file = find_file(name).await?;
    let (macro_name, config) = read_macro(&file).await.ok()?;
    insert(macro_name.clone(), config.clone());
    if macro_name != name { insert(name.to_owned(), config.clone()); }
    Some(config)
}

/// Macros without `hide_from_cloud` (TS `getCloudMacros`).
pub fn cloud_macros() -> Map<String, Value> {
    all().into_iter().filter(|(_, config)| config.get("hide_from_cloud") != Some(&Value::Bool(true)))
        .map(|(name, mut config)| {
            if let Value::Object(map) = &mut config { map.remove("hideFromCloud"); }
            (name, config)
        }).collect()
}
