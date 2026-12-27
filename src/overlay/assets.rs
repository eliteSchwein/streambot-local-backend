//! Asset configs (`assets_configs/*.yaml`, TS AssetHelper): what an alert shows and does, loaded
//! with an automatic media duration and normalized WLED controls, and managed from the panel
//! (TS `api/Assets/Assets*Api`).
//! The Redis copy of the raw files (`asset_<name>`) is not kept.
use crate::{abstracts::api::{api_error, FnApi}, config::{self, file::config_root, managed::{Folder, Spec}}, internal::log, macros::{js, template::to_js_string},
    server::{apis::register, registry}};
use anyhow::{anyhow, Result};
use serde_json::{json, Map, Value};
use std::{collections::HashMap, path::{Path, PathBuf}, sync::{LazyLock, Mutex}, time::Duration};

const SPEC: Spec = Spec { folder: "assets_configs", label: "asset config", extensions: &["yaml", "yml", "json"] };
const WLED_CHANNELS: [&str; 5] = ["red", "green", "blue", "white", "effect"];

fn folder() -> Folder { Folder::new(SPEC) }

static CONFIGS: LazyLock<Mutex<Map<String, Value>>> = LazyLock::new(Default::default);
/// `(size and modification time, duration)`
type ProbedDuration = (String, Option<u64>);
/// Probe results per media file, valid while the file keeps its size and modification time.
static DURATIONS: LazyLock<Mutex<HashMap<PathBuf, ProbedDuration>>> = LazyLock::new(Default::default);

fn lock() -> std::sync::MutexGuard<'static, Map<String, Value>> { CONFIGS.lock().unwrap_or_else(|e| e.into_inner()) }

// ---- asset files ----------------------------------------------------------------------------

/// The folder of the media files (TS `assetRoot`).
pub fn media_root() -> PathBuf { config_root().join("assets") }

/// TS `resolveAssetPath`: a path inside the media folder, never outside of it.
pub fn resolve(input: &str) -> Result<PathBuf> {
    let root = media_root();
    let mut resolved = root.clone();
    for part in input.replace('\\', "/").split('/') {
        match part {
            "" | "." => {}
            ".." => { if resolved == root { return Err(anyhow!("path must stay inside assets directory")); } resolved.pop(); }
            other => resolved.push(other),
        }
    }
    Ok(resolved)
}

fn has_extension(path: &str, extensions: &[&str]) -> bool {
    path.rsplit_once('.').is_some_and(|(_, extension)| extensions.iter().any(|candidate| extension.eq_ignore_ascii_case(candidate)))
}

/// TS `imageRegex`.
pub fn is_image(path: &str) -> bool { has_extension(path, &["jpg", "jpeg", "png", "webp", "gif", "bmp", "avif", "svg"]) }

/// TS `videoRegex`.
pub fn is_video(path: &str) -> bool { has_extension(path, &["mp4", "webm"]) }

// ---- WLED controls --------------------------------------------------------------------------

fn channel(value: Option<&Value>) -> Option<Value> {
    let value = value.filter(|v| !v.is_null() && v.as_str() != Some(""))?;
    let number = js::to_number(value);
    number.is_finite().then(|| js::number((number + 0.5).floor().clamp(0.0, 255.0)))
}

fn control(value: &Value) -> Value {
    if let Value::String(color) = value { return json!({"color": color}); }
    let mut control = value.as_object().cloned().unwrap_or_default();
    for key in WLED_CHANNELS {
        match channel(control.get(key)) { Some(normalized) => { control.insert(key.into(), normalized); } None => { control.shift_remove(key); } }
    }
    Value::Object(control)
}

/// TS `normalizeWledControls`: `{name: {red, green, blue, white, effect, color, ...}}`.
pub fn normalize_wled_controls(value: &Value) -> Map<String, Value> {
    if !js::truthy(value) { return Map::new(); }
    match value {
        Value::String(color) => Map::from_iter([("default".to_owned(), json!({"color": color}))]),
        Value::Array(entries) => entries.iter().fold(Map::new(), |mut result, entry| { result.extend(normalize_wled_controls(entry)); result }),
        Value::Object(map) => {
            let direct = WLED_CHANNELS.iter().any(|key| map.contains_key(*key)) || map.contains_key("color") || map.contains_key("default_color");
            if direct {
                let name = map.get("name").filter(|n| !n.is_null()).map_or("default".to_owned(), js::to_string);
                return Map::from_iter([(name, control(value))]);
            }
            map.iter().map(|(name, entry)| (name.clone(), control(entry))).collect()
        }
        _ => Map::new(),
    }
}

/// The `[wled <name>]` sections of the `.env` (TS `getWledConfigs`), channels clamped to 0..255.
pub fn wled_configs() -> Map<String, Value> {
    let Some(config) = config::try_get() else { return Map::new() };
    config.sections_with_prefix("wled").map(|(name, values)| {
        let mut normalized: Map<String, Value> = values.iter().map(|(key, value)| (key.clone(), json!(value))).collect();
        for key in WLED_CHANNELS {
            match channel(normalized.get(key)) { Some(value) => { normalized.insert(key.into(), value); } None => { normalized.shift_remove(key); } }
        }
        (name.to_owned(), Value::Object(normalized))
    }).collect()
}

// ---- media duration -------------------------------------------------------------------------

fn has_valid_duration(value: &Value) -> bool {
    if value.is_null() || value.as_str() == Some("") { return false; }
    let duration = js::to_number(value);
    duration.is_finite() && duration >= 0.0
}

/// The local files an asset plays, sound first and then video (TS `collectMediaReferences`).
fn media_references(config: &Value) -> Vec<String> {
    fn add(value: &Value, found: &mut Vec<String>) {
        match value {
            Value::String(text) if !text.trim().is_empty() => { let text = text.trim().to_owned(); if !found.contains(&text) { found.push(text); } }
            Value::Array(entries) => for entry in entries { add(entry, found); },
            Value::Object(map) => for key in ["path", "file", "filename", "src", "asset", "url", "value"] { if let Some(inner) = map.get(key) { add(inner, found); } },
            _ => {}
        }
    }
    let mut found = Vec::new();
    for key in ["sound", "video"] { if let Some(value) = config.get(key) { add(value, &mut found); } }
    found
}

/// Where a media reference lives: `(root, relative path)`; `None` for URLs and API paths.
fn local_reference(reference: &str, assets: &Path, compressed: &Path) -> Option<(PathBuf, String)> {
    let normalized = reference.trim().replace('\\', "/");
    if normalized.is_empty() || ["http://", "https://", "file://", "/api/"].iter().any(|prefix| normalized.starts_with(prefix)) { return None; }
    let normalized = normalized.split(['?', '#']).next().unwrap_or("").trim_start_matches('/').to_owned();
    if normalized.is_empty() { return None; }
    for prefix in ["compressed/", "compressed_assets/"] {
        if let Some(rest) = normalized.strip_prefix(prefix) { return Some((compressed.to_path_buf(), rest.to_owned())); }
    }
    Some((assets.to_path_buf(), normalized.strip_prefix("assets/").unwrap_or(&normalized).to_owned()))
}

fn media_file(reference: &str, asset: &str) -> Option<PathBuf> {
    let root = config_root();
    let (base, relative) = local_reference(reference, &root.join("assets"), &root.join("compressed_assets"))?;
    let mut resolved = base.clone();
    for part in relative.split('/') {
        match part { "" | "." => {} ".." => { resolved.pop(); } other => resolved.push(other) }
    }
    if resolved != base && !resolved.starts_with(&base) {
        log::warn(&format!("asset duration path rejected for {asset}: {}", resolved.display()));
        return None;
    }
    if !resolved.exists() { log::warn(&format!("asset duration media file not found for {asset}: {}", resolved.display())); return None; }
    if !resolved.is_file() { log::warn(&format!("asset duration path is not a file for {asset}: {}", resolved.display())); return None; }
    Some(resolved)
}

/// Seconds (rounded up) from an `ffprobe -of json` answer.
fn parse_probe(output: &str) -> Option<u64> {
    let parsed: Value = serde_json::from_str(output).ok()?;
    let streams = parsed["streams"].as_array().cloned().unwrap_or_default();
    std::iter::once(parsed["format"]["duration"].clone()).chain(streams.iter().map(|stream| stream["duration"].clone()))
        .filter_map(|value| js::to_string(&value).trim().parse::<f64>().ok()).find(|duration| duration.is_finite() && *duration >= 0.0).map(|duration| duration.ceil() as u64)
}

async fn probe(file: &Path, asset: &str) -> Option<u64> {
    let key = std::fs::metadata(file).ok().map(|m| format!("{}:{:?}", m.len(), m.modified().ok()));
    if let Some(key) = &key
        && let Some((cached, duration)) = DURATIONS.lock().unwrap_or_else(|e| e.into_inner()).get(file) && cached == key { return *duration; }
    let output = tokio::time::timeout(Duration::from_secs(15), tokio::process::Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "format=duration:stream=duration", "-of", "json"]).arg(file).kill_on_drop(true).output()).await;
    let duration = match output {
        Err(_) => { log::warn(&format!("ffprobe failed for asset {asset}: timed out")); None }
        Ok(Err(error)) => { log::warn(&format!("ffprobe failed for asset {asset}: {error}")); None }
        Ok(Ok(output)) if !output.status.success() => { log::warn(&format!("ffprobe exited with status {} for asset {asset}", output.status.code().map_or("null".to_owned(), |c| c.to_string()))); None }
        Ok(Ok(output)) => {
            let duration = parse_probe(&String::from_utf8_lossy(&output.stdout));
            if duration.is_none() { log::warn(&format!("ffprobe returned no valid duration for asset {asset}")); }
            duration
        }
    };
    if let Some(key) = key { DURATIONS.lock().unwrap_or_else(|e| e.into_inner()).insert(file.to_path_buf(), (key, duration)); }
    duration
}

async fn add_media_duration(name: &str, mut config: Map<String, Value>) -> Map<String, Value> {
    if config.get("duration").is_some_and(has_valid_duration) {
        let duration = js::to_number(&config["duration"]);
        config.insert("duration".into(), js::number(duration));
        return config;
    }
    config.shift_remove("duration");
    let references = media_references(&Value::Object(config.clone()));
    if references.is_empty() { return config; }
    for reference in references {
        let Some(file) = media_file(&reference, name) else { continue };
        if let Some(duration) = probe(&file, name).await {
            config.insert("duration".into(), json!(duration));
            return config;
        }
    }
    log::warn(&format!("automatic duration detection failed for asset {name}"));
    config
}

// ---- configs --------------------------------------------------------------------------------

/// TS `normalizeAssetConfig`.
async fn normalize(name: &str, config: &Value) -> Map<String, Value> {
    let mut normalized = config.as_object().cloned().unwrap_or_default();
    if !normalized.get("name").is_some_and(|n| !n.is_null()) { normalized.insert("name".into(), json!(name)); }
    let mut normalized = add_media_duration(name, normalized).await;
    let wled = match (normalized.get("lamp_color"), normalized.get("wled")) {
        (Some(lamp), None) => normalize_wled_controls(&lamp.clone()),
        (_, wled) => normalize_wled_controls(&wled.cloned().unwrap_or(Value::Null)),
    };
    normalized.insert("wled".into(), Value::Object(wled));
    normalized.shift_remove("lamp_color");
    normalized
}

fn file_name_of(path: &Path) -> String { path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default() }

/// The asset name a config file declares, else its file name.
fn name_in(path: &Path) -> Option<String> {
    let parsed = Folder::parse(path, &std::fs::read_to_string(path).ok()?).ok()?;
    parsed.get("name").filter(|n| js::truthy(n)).map(js::to_string)
}

async fn load_file(folder: &Folder, path: &Path) -> Result<Option<(String, Value)>> {
    let content = tokio::fs::read_to_string(path).await?;
    let config = Folder::parse(path, &content)?;
    let name = config.get("name").filter(|n| !n.is_null()).map_or_else(|| file_name_of(path), js::to_string);
    if name.is_empty() { return Ok(None); }
    let mut normalized = normalize(&name, &config).await;
    normalized.insert("file".into(), json!(folder.relative(path)));
    Ok(Some((name, Value::Object(normalized))))
}

/// Reads every asset config again (TS `loadAssetConfigs`).
pub async fn load() {
    let folder = folder();
    let files = tokio::task::spawn_blocking(|| { let folder = self::folder(); let _ = std::fs::create_dir_all(folder.root()); folder.walk(folder.root()) }).await.unwrap_or_default();
    let mut loaded = Map::new();
    for path in files {
        match load_file(&folder, &path).await {
            Ok(Some((name, config))) => { loaded.insert(name, config); }
            Ok(None) => {}
            Err(error) => log::warn(&format!("failed to load asset config file {}: {error}", path.display())),
        }
    }
    *lock() = loaded;
}

/// All configs by asset name (TS `getAssetConfigs`).
pub async fn all() -> Map<String, Value> {
    if lock().is_empty() { load().await; }
    lock().clone()
}

/// The file of the asset `name`: by the name a file declares or by its file name.
fn find_file(name: &str) -> Option<PathBuf> {
    let folder = folder();
    let _ = std::fs::create_dir_all(folder.root());
    folder.walk(folder.root()).into_iter().find(|path| name_in(path).as_deref() == Some(name) || file_name_of(path) == name)
}

pub async fn get(name: &str) -> Option<Value> {
    if name.is_empty() { return None; }
    if lock().is_empty() { load().await; }
    if let Some(config) = lock().get(name) { return Some(config.clone()); }
    // A new or renamed asset may exist on disk before the next load.
    let folder = folder();
    let wanted = name.to_owned();
    let path = tokio::task::spawn_blocking(move || find_file(&wanted)).await.ok().flatten()?;
    match load_file(&folder, &path).await {
        Ok(Some((asset, config))) => {
            let mut configs = lock();
            configs.insert(asset.clone(), config.clone());
            if asset != name { configs.insert(name.to_owned(), config.clone()); }
            Some(config)
        }
        Ok(None) => None,
        Err(error) => { log::warn(&format!("failed to load asset config {name}")); log::warn(&error.to_string()); None }
    }
}

pub async fn is_present(name: &str) -> bool {
    if name.is_empty() { return false; }
    if lock().is_empty() { load().await; }
    if lock().contains_key(name) { return true; }
    let name = name.to_owned();
    tokio::task::spawn_blocking(move || find_file(&name).is_some()).await.unwrap_or(false)
}

fn non_empty(value: &Value) -> bool {
    match value { Value::String(text) => !text.trim().is_empty(), Value::Array(list) => !list.is_empty(), Value::Object(map) => !map.is_empty(), _ => false }
}

/// Whether the config shows or does anything; duration, color, volume and channel only modify.
pub fn has_content_in(config: &Value) -> bool {
    ["sound", "icon", "message", "video", "image", "speak_message", "wled", "start_macros", "idle_macros", "end_macros"].iter().any(|key| config.get(*key).is_some_and(non_empty))
}

pub async fn has_content(name: &str) -> bool {
    match get(name).await { Some(config) => has_content_in(&config), None => false }
}

/// `notify_assets_update` (TS `emitAssetConfigUpdate`).
pub async fn emit_update() {
    registry::notify("notify_assets_update", json!({"assets": all().await, "wled": wled_configs()}));
    crate::system::storage::emit_update();
}

// ---- files ----------------------------------------------------------------------------------

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work).await.map_err(|error| anyhow!("file task failed: {error}"))?
}

pub async fn read(input: &str) -> Result<Value> {
    let input = input.to_owned();
    blocking(move || {
        let folder = folder();
        let file = folder.read(&input, name_in)?;
        let path = file["path"].clone();
        let parsed = Folder::parse(Path::new(path.as_str().unwrap_or("")), file["content"].as_str().unwrap_or(""))?;
        Ok(json!({"path": path, "content": parsed}))
    }).await
}

pub async fn edit(input: &str, content: &str) -> Result<Value> {
    let (input, content) = (input.to_owned(), content.to_owned());
    let path = blocking(move || folder().edit(&input, &content, name_in)).await?;
    load().await;
    emit_update().await;
    crate::events::spawn_update();
    Ok(json!({"path": folder().relative(&path)}))
}

pub async fn delete(input: &str) -> Result<Value> {
    let input = input.to_owned();
    let relative = blocking(move || {
        let folder = folder();
        let path = folder.resolve_existing(&input, name_in)?;
        if path.is_dir() { std::fs::remove_dir_all(&path)?; } else { std::fs::remove_file(&path)?; }
        Ok(folder.relative(&path))
    }).await?;
    load().await;
    emit_update().await;
    crate::events::spawn_update();
    Ok(json!({"path": relative}))
}

fn default_asset() -> Value {
    json!({"sound": "", "icon": "", "message": "", "duration": 5, "color": "66BB6A", "channel": "raid", "start_macros": [], "idle_macros": [], "end_macros": [], "wled": {}})
}

fn okay(result: Result<Value>) -> Value {
    match result {
        Ok(Value::Object(fields)) => { let mut response = Map::from_iter([("status".to_owned(), json!("okay"))]); response.extend(fields); Value::Object(response) }
        Ok(other) => other,
        Err(error) => api_error(format!("{error:#}")),
    }
}

fn first_text(data: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| data.get(*key).filter(|v| !v.is_null())).map(to_js_string)
}

pub fn register_apis() -> std::result::Result<(), String> {
    register(FnApi::post("assets/list", "assets_list", |_| async move {
        load().await;
        json!({"assets": all().await, "wled": wled_configs()})
    }))?;
    register(FnApi::post("assets/read", "assets_read", |data| async move {
        match read(&first_text(&data, &["path", "name"]).unwrap_or_default()).await { Ok(value) => value, Err(error) => api_error(format!("{error:#}")) }
    }))?;
    register(FnApi::post("assets/edit", "assets_edit", |data| async move {
        let Some(target) = first_text(&data, &["path", "name"]).filter(|t| !t.is_empty()) else { return api_error("asset path or name is required") };
        let content = match data.get("content") {
            Some(Value::String(text)) => text.clone(),
            _ => match serde_saphyr::to_string(data.get("asset").filter(|v| !v.is_null()).unwrap_or(&default_asset())) { Ok(yaml) => yaml, Err(error) => return api_error(error) },
        };
        okay(edit(&target, &content).await)
    }))?;
    register(FnApi::post("assets/delete", "assets_delete", |data| async move {
        okay(delete(&first_text(&data, &["path", "name"]).unwrap_or_default()).await)
    }))?;
    register(FnApi::post("assets/exists", "assets_exists", |data| async move {
        let name = data.get("name").filter(|v| !v.is_null()).map(to_js_string).unwrap_or_default().trim().to_owned();
        if name.is_empty() { return api_error("asset name is required"); }
        let exists = is_present(&name).await;
        json!({"name": name, "exists": exists})
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wled_controls_are_normalized_like_the_panel_stores_them() {
        assert!(normalize_wled_controls(&json!("")).is_empty() && normalize_wled_controls(&json!(5)).is_empty());
        assert_eq!(Value::Object(normalize_wled_controls(&json!("ff0000"))), json!({"default": {"color": "ff0000"}}));
        assert_eq!(Value::Object(normalize_wled_controls(&json!({"red": "300", "green": 12.5, "blue": "x", "white": "", "name": "lamp"}))),
            json!({"lamp": {"red": 255, "green": 13, "name": "lamp"}}));
        assert_eq!(Value::Object(normalize_wled_controls(&json!({"desk": "00ff00", "tv": {"effect": -4, "red": 1}}))),
            json!({"desk": {"color": "00ff00"}, "tv": {"effect": 0, "red": 1}}));
        assert_eq!(Value::Object(normalize_wled_controls(&json!([{"color": "a"}, {"name": "b", "red": 1}]))), json!({"default": {"color": "a"}, "b": {"name": "b", "red": 1}}));
    }

    #[test]
    fn media_references_come_sound_first_and_unique() {
        assert_eq!(media_references(&json!({"video": ["b.mp4", {"path": "a.mp3"}], "sound": [" a.mp3 ", {"file": "c.mp3", "x": "ignored"}, 5]})), ["a.mp3", "c.mp3", "b.mp4"]);
        assert!(media_references(&json!({"message": "hi"})).is_empty());
    }

    #[test]
    fn local_references_pick_their_root() {
        let (assets, compressed) = (Path::new("/a"), Path::new("/c"));
        assert_eq!(local_reference("assets/x/y.mp3?v=1", assets, compressed), Some((assets.to_path_buf(), "x/y.mp3".into())));
        assert_eq!(local_reference("/compressed/y.webm", assets, compressed), Some((compressed.to_path_buf(), "y.webm".into())));
        assert_eq!(local_reference("compressed_assets\\y.opus", assets, compressed), Some((compressed.to_path_buf(), "y.opus".into())));
        assert_eq!(local_reference("y.mp3", assets, compressed), Some((assets.to_path_buf(), "y.mp3".into())));
        assert!(["https://x/y.mp3", "file:///y.mp3", "/api/x", "  ", "#a"].iter().all(|r| local_reference(r, assets, compressed).is_none()));
    }

    #[test]
    fn media_paths_stay_inside_the_folder() {
        assert!(resolve("../x").is_err() && resolve("a/../../x").is_err());
        assert_eq!(resolve("a//b/./c.png").unwrap(), media_root().join("a/b/c.png"));
        assert!(is_image("a/B.JPEG") && !is_image("a.mp4") && is_video("v.WEBM") && !is_video("a.mp3"));
    }

    #[test]
    fn probe_output_is_rounded_up() {
        assert_eq!(parse_probe(r#"{"format": {"duration": "2.01"}}"#), Some(3));
        assert_eq!(parse_probe(r#"{"format": {}, "streams": [{"codec": "x"}, {"duration": "4.0"}]}"#), Some(4));
        assert_eq!(parse_probe(r#"{"format": {"duration": "N/A"}}"#), None);
        assert_eq!(parse_probe("not json"), None);
    }

    #[tokio::test]
    async fn configs_get_a_name_numeric_duration_and_wled_controls() {
        let normalized = Value::Object(normalize("boom", &json!({"sound": "https://x/y.mp3", "duration": "7", "lamp_color": "ff0000"})).await);
        assert_eq!(normalized, json!({"sound": "https://x/y.mp3", "duration": 7, "name": "boom", "wled": {"default": {"color": "ff0000"}}}));
        let named = Value::Object(normalize("file_name", &json!({"name": "shown", "wled": {"red": 1}, "duration": ""})).await);
        assert_eq!(named, json!({"name": "shown", "wled": {"default": {"red": 1}}}), "an empty duration is dropped");
    }

    #[test]
    fn only_content_makes_an_asset_do_something() {
        assert!(!has_content_in(&json!({"duration": 5, "color": "fff", "sound": "  ", "wled": {}, "start_macros": []})));
        assert!(has_content_in(&json!({"message": "hi"})) && has_content_in(&json!({"end_macros": ["a"]})) && has_content_in(&json!({"wled": {"default": {}}})));
    }
}
