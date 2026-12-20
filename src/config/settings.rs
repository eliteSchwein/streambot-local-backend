//! ~/.config/streambot/streambot-settings.json (TS ConfigHelper system config).
//!
//! Stored as JSON and normalized against `defaults()`: every default key is
//! present and keeps its type (strings like "true"/"8" are coerced the way the
//! TS `booleanSetting`/`numberSetting` helpers did). Keys without a default
//! (e.g. `touch_dashboard` contents) are kept as they are.
use super::file::config_root;
use crate::{internal::log, server::registry};
use serde_json::{json, Map, Value};
use std::{path::PathBuf, sync::{Arc, OnceLock, RwLock}};

pub const FILE_NAME: &str = "streambot-settings.json";

/// Called with `(previous, next)` after every change, from file edits or `update`.
pub type Listener = Arc<dyn Fn(&Value, &Value) + Send + Sync>;

static CURRENT: OnceLock<RwLock<Value>> = OnceLock::new();
static LISTENERS: OnceLock<RwLock<Vec<Listener>>> = OnceLock::new();
static WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn current() -> &'static RwLock<Value> { CURRENT.get_or_init(|| RwLock::new(normalize(&Value::Null))) }
pub fn path() -> PathBuf { config_root().join(FILE_NAME) }

pub fn defaults() -> Value {
    json!({
        "language": "en",
        "command_language": "",
        "touch_wallpaper": "",
        "asset_tune": {
            "ffmpeg_bin": "ffmpeg", "ffprobe_bin": "ffprobe", "codec": "vp9",
            "auto_compress_upload": false, "image_compress_level": 6, "image_compress_percent": 80,
            "audio_bitrate": "128k", "disable_nv": false, "disable_amf": false, "disable_qsv": false, "disable_vaapi": false
        },
        "tts": {"enabled": false, "voices": {}},
        "theme": {"default_color": "ff9800"},
        "cava": {"bars": 36, "framerate": 60, "source": "music", "output": {"channels": "mono"}, "targets": {}},
        "giveaway": {
            "giveawayCommand": "ticket", "progress_interval_seconds": 60, "require_follower": false,
            "minimum_follow_seconds": 0, "require_subscriber": false, "minimum_sub_tier": 0,
            "minimum_sub_months": 0, "require_vip": false, "require_moderator": false
        },
        "category_library": {
            "enabled": false, "auto_create": true, "fetch_cover": true, "fetch_steam_wallpaper": true,
            "auto_theme_color": true, "apply_theme_color": true, "apply_media": true, "apply_custom_css": true,
            "apply_obs_filters": true, "apply_channel_points": true,
            "media_slots": [
                {"name": "horizontal", "target": "horizontal", "orientation": "horizontal", "autoplay": true, "loop": true, "muted": true},
                {"name": "vertical", "target": "vertical", "orientation": "vertical", "autoplay": true, "loop": true, "muted": true}
            ]
        },
        "virtual_audio_cables": [
            {"id": "overlay", "name": "Streambot Overlay Cable", "enabled": true, "channels": ["alert", "tts", "music"]}
        ],
        "touch_dashboard": {},
        "local_admin_panel": {}
    })
}

fn coerce_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Some(true),
            "false" | "0" | "no" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn coerce_number(value: &Value) -> Option<Value> {
    match value {
        Value::Number(_) => Some(value.clone()),
        Value::String(text) => {
            let number = text.trim().parse::<f64>().ok().filter(|n| n.is_finite())?;
            // JS has one number type; keep integral values integral in the JSON.
            if number.fract() == 0.0 && number.abs() < 9e15 { Some(Value::from(number as i64)) }
            else { serde_json::Number::from_f64(number).map(Value::Number) }
        }
        _ => None,
    }
}

/// Fill `raw` with `default`'s keys and types. Arrays are taken as-is when the
/// raw value is an array; objects recurse.
fn conform(raw: &Value, default: &Value) -> Value {
    match default {
        Value::Object(defaults) => {
            let mut result = match raw { Value::Object(map) => map.clone(), _ => Map::new() };
            for (key, default_value) in defaults {
                let value = conform(result.get(key).unwrap_or(&Value::Null), default_value);
                result.insert(key.clone(), value);
            }
            Value::Object(result)
        }
        Value::Bool(fallback) => Value::Bool(coerce_bool(raw).unwrap_or(*fallback)),
        Value::Number(_) => coerce_number(raw).unwrap_or_else(|| default.clone()),
        Value::String(fallback) => match raw {
            Value::String(text) if !text.trim().is_empty() || fallback.is_empty() => Value::String(text.trim().to_owned()),
            _ => default.clone(),
        },
        Value::Array(_) => if raw.is_array() { raw.clone() } else { default.clone() },
        Value::Null => raw.clone(),
    }
}

/// TS `normalizeSystemConfig`.
pub fn normalize(raw: &Value) -> Value {
    let mut raw = match raw { Value::Object(map) => map.clone(), _ => Map::new() };
    // Legacy spellings of the category library switch.
    let mut library = match raw.remove("categoryLibrary").or_else(|| raw.get("category_library").cloned()) {
        Some(Value::Bool(enabled)) => json!({"enabled": enabled}),
        Some(Value::Object(map)) => Value::Object(map),
        _ => json!({}),
    };
    for legacy in ["category_library_enabled", "categoryLibraryEnabled"] {
        if let Some(enabled) = raw.remove(legacy) { library["enabled"] = enabled; }
    }
    raw.insert("category_library".into(), library);

    if let Some(giveaway) = raw.get_mut("giveaway").and_then(Value::as_object_mut) {
        let command = giveaway.get("giveawayCommand").filter(|value| !value.is_null()).or_else(|| giveaway.get("command"));
        let command = command.map(crate::macros::js::to_string).unwrap_or_default().trim().trim_start_matches('!').to_lowercase();
        giveaway.remove("command");
        giveaway.insert("giveawayCommand".into(), json!(if command.is_empty() { "ticket".to_owned() } else { command }));
    }
    let raw_cava = raw.get("cava").unwrap_or(&Value::Null);
    let source = raw_cava.get("source").filter(|value| !value.is_null()).unwrap_or(&raw_cava["input"]["source"]);
    let cava_source = crate::cava::source(source);
    let mut result = conform(&Value::Object(raw), &defaults());
    let language = result["language"].as_str().unwrap_or("en").to_ascii_lowercase();
    result["language"] = json!(if language == "de" { "de" } else { "en" });
    let command_language = result["command_language"].as_str().unwrap_or("").to_ascii_lowercase();
    result["command_language"] = json!(if matches!(command_language.as_str(), "en" | "de") { command_language } else { String::new() });
    if !matches!(result["asset_tune"]["codec"].as_str(), Some("vp9" | "av1")) { result["asset_tune"]["codec"] = json!("vp9"); }
    result["cava"]["source"] = json!(cava_source);
    let color = result["theme"]["default_color"].as_str().unwrap_or("").trim_start_matches('#').to_ascii_lowercase();
    let valid_color = (color.len() == 6 || color.len() == 3) && color.chars().all(|c| c.is_ascii_hexdigit());
    result["theme"]["default_color"] = json!(if valid_color { color } else { "ff9800".into() });
    result
}

fn serialize(value: &Value) -> String {
    format!("{}\n", serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".into()))
}

/// Writes only when the content differs, so the file watcher does not loop.
fn write_file(value: &Value) -> std::io::Result<()> {
    let path = path();
    let content = serialize(value);
    if std::fs::read_to_string(&path).is_ok_and(|existing| existing == content) { return Ok(()); }
    if let Some(parent) = path.parent() { std::fs::create_dir_all(parent)?; }
    let temp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&temp, content)?;
    std::fs::rename(&temp, &path)
}

/// Reads the file, repairing it only when normalization changed something.
pub fn load() -> Value {
    let normalized = match std::fs::read_to_string(path()) {
        Ok(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(parsed) => {
                let normalized = normalize(&parsed);
                if serialize(&parsed) != serialize(&normalized) {
                    if let Err(error) = write_file(&normalized) { log::warn(&format!("failed to repair settings: {error}")); }
                }
                normalized
            }
            Err(error) => {
                log::warn(&format!("invalid {FILE_NAME}, using defaults: {error}"));
                normalize(&Value::Null)
            }
        },
        Err(_) => {
            let normalized = normalize(&Value::Null);
            if let Err(error) = write_file(&normalized) { log::warn(&format!("failed to create settings: {error}")); }
            normalized
        }
    };
    *current().write().unwrap_or_else(|e| e.into_inner()) = normalized.clone();
    normalized
}

/// Re-reads after an external edit and informs listeners.
pub fn reload_from_disk() {
    let previous = get();
    let next = load();
    if previous != next { changed(&previous, &next); }
}

pub fn get() -> Value { current().read().unwrap_or_else(|e| e.into_inner()).clone() }

/// Section helper, e.g. `settings::section("giveaway")`.
pub fn section(name: &str) -> Value { get().get(name).cloned().unwrap_or(Value::Null) }

fn shallow_merge(base: &Value, patch: &Value) -> Value {
    let mut result = base.as_object().cloned().unwrap_or_default();
    if let Value::Object(patch) = patch { for (k, v) in patch { result.insert(k.clone(), v.clone()); } }
    Value::Object(result)
}

/// TS `writeSystemConfig`: sections merge one level deep, except
/// `virtual_audio_cables` and `cava.targets`, which are replaced.
pub fn update(patch: &Value) -> anyhow::Result<Value> {
    let (previous, next) = {
        let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let previous = get();
        let mut merged = shallow_merge(&previous, patch);
        for key in ["asset_tune", "tts", "theme", "giveaway", "category_library", "touch_dashboard", "local_admin_panel"] {
            if let Some(section) = patch.get(key).filter(|v| v.is_object()) {
                merged[key] = shallow_merge(&previous[key], section);
            }
        }
        if let Some(cava) = patch.get("cava").filter(|v| v.is_object()) {
            let mut section = shallow_merge(&previous["cava"], cava);
            section["output"] = shallow_merge(&previous["cava"]["output"], cava.get("output").unwrap_or(&Value::Null));
            section["targets"] = cava.get("targets").cloned().unwrap_or_else(|| previous["cava"]["targets"].clone());
            merged["cava"] = section;
        }
        let next = normalize(&merged);
        write_file(&next)?;
        *current().write().unwrap_or_else(|e| e.into_inner()) = next.clone();
        (previous, next)
    };
    registry::notify("notify_settings_update", next.clone());
    if previous != next { changed(&previous, &next); }
    Ok(next)
}

pub fn subscribe(listener: impl Fn(&Value, &Value) + Send + Sync + 'static) {
    LISTENERS.get_or_init(Default::default).write().unwrap_or_else(|e| e.into_inner()).push(Arc::new(listener));
}

fn changed(previous: &Value, next: &Value) {
    let listeners = LISTENERS.get().map(|l| l.read().unwrap_or_else(|e| e.into_inner()).clone()).unwrap_or_default();
    for listener in listeners { listener(previous, next); }
}

pub fn language() -> String { get()["language"].as_str().unwrap_or("en").to_owned() }

/// Chat reply language; falls back to `language` when unset.
pub fn command_language() -> String {
    let settings = get();
    match settings["command_language"].as_str() {
        Some(language) if !language.is_empty() => language.to_owned(),
        _ => settings["language"].as_str().unwrap_or("en").to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_defaults_and_coerces() {
        let value = normalize(&json!({"language": "DE", "giveaway": {"require_vip": "yes", "minimum_sub_tier": "2"}, "theme": {"default_color": "#ABCDEF"}}));
        assert_eq!(value["language"], "de");
        assert_eq!(value["giveaway"]["require_vip"], true);
        assert_eq!(value["giveaway"]["minimum_sub_tier"], 2);
        assert_eq!(value["giveaway"]["giveawayCommand"], "ticket");
        assert_eq!(value["theme"]["default_color"], "abcdef");
        assert_eq!(value["tts"]["enabled"], false);
    }

    #[test]
    fn legacy_category_library_flag() {
        assert_eq!(normalize(&json!({"categoryLibrary": true}))["category_library"]["enabled"], true);
        assert_eq!(normalize(&json!({"category_library_enabled": "on"}))["category_library"]["enabled"], true);
    }

    #[test]
    fn invalid_values_fall_back() {
        let value = normalize(&json!({"asset_tune": {"codec": "h264"}, "cava": {"source": "x"}, "command_language": "fr"}));
        assert_eq!(value["asset_tune"]["codec"], "vp9");
        assert_eq!(value["cava"]["source"], "music");
        let legacy = normalize(&json!({"cava": {"input": {"source": "streambot_tts.monitor"}}}));
        assert_eq!(legacy["cava"]["source"], "tts");
        assert_eq!(value["command_language"], "");
    }
}
