//! Settings and `.env` APIs (TS `api/Settings/*`, `api/Common/UpdateConfigApi`).
//! The `.env` is only read at startup, so a change through `config/update` is saved at once but
//! used after the next start (TS reloaded it on the fly).
use crate::{abstracts::api::{api_error, FnApi}, config::{self, settings}, macros::js, server::{apis::register, registry}};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

fn env_path() -> PathBuf { Path::new(env!("CARGO_MANIFEST_DIR")).join(".env") }

/// TS `getRawConfig`: `{raw, parsed, system_config}`.
pub fn raw() -> Value {
    let sections: Map<String, Value> = config::try_get().map(|config| config.sections.iter()
        .map(|(name, values)| (name.clone(), Value::Object(values.iter().map(|(key, value)| (key.clone(), json!(value))).collect()))).collect()).unwrap_or_default();
    let system = settings::get();
    let mut parsed = sections;
    parsed.insert("system_config".into(), system.clone());
    json!({"raw": std::fs::read_to_string(env_path()).unwrap_or_default(), "parsed": parsed, "system_config": system})
}

/// `notify_config_update` (sent at start and after a reload).
pub fn emit_update() { registry::notify("notify_config_update", json!({"data": raw()})); }

/// Asset files the touch wallpaper may point at.
fn is_media(path: &str) -> bool {
    let lower = path.to_lowercase();
    [".jpg", ".jpeg", ".png", ".webp", ".gif", ".bmp", ".avif", ".svg", ".mp4", ".webm"].iter().any(|extension| lower.ends_with(extension))
}

fn wallpaper(data: &Value) -> Value {
    let requested = ["path", "touch_wallpaper"].iter().find_map(|key| data.get(*key).filter(|v| !v.is_null())).map(js::to_string).unwrap_or_default()
        .replace('\\', "/").trim_start_matches('/').trim().to_owned();
    let set = |path: &str| settings::update(&json!({"touch_wallpaper": path}));
    if requested.is_empty() {
        return match set("") { Ok(settings) => json!({"success": true, "touch_wallpaper": "", "settings": settings}), Err(error) => json!({"success": false, "error": error.to_string()}) };
    }
    let root = config::file::config_root().join("assets");
    let mut resolved = root.clone();
    for part in requested.split('/') {
        match part {
            "" | "." => {}
            ".." => { if resolved == root { return json!({"success": false, "error": "path must stay inside assets directory"}); } resolved.pop(); }
            other => resolved.push(other),
        }
    }
    if !resolved.exists() { return json!({"success": false, "error": "wallpaper asset not found"}); }
    if !resolved.is_file() { return json!({"success": false, "error": "wallpaper asset must be a file"}); }
    if !is_media(&requested) { return json!({"success": false, "error": "wallpaper asset must be an image or video"}); }
    let normalized = resolved.strip_prefix(&root).unwrap_or(&resolved).to_string_lossy().replace('\\', "/");
    match set(&normalized) {
        Ok(settings) => json!({"success": true, "touch_wallpaper": normalized, "settings": settings}),
        Err(error) => json!({"success": false, "error": error.to_string()}),
    }
}

pub fn register_apis() -> Result<(), String> {
    register(FnApi::get("settings/get", "settings_get", |_| async move { settings::get() }))?;
    register(FnApi::post("settings/save", "settings_save", |data| async move {
        let patch = if data.is_object() { data } else { json!({}) };
        match settings::update(&patch) {
            Ok(saved) => {
                // PORT-LINK(category_library): emitCategoryLibraryUpdate() when `category_library` was saved.
                // PORT-LINK(audio): the virtual audio cables are applied when `virtual_audio_cables` was saved.
                saved
            }
            Err(error) => api_error(error),
        }
    }))?;
    register(FnApi::post("settings/touch_wallpaper", "settings_touch_wallpaper", |data| async move { wallpaper(&data) }))?;
    register(FnApi::post("config/update", "update_config", |data| async move {
        let Some(content) = data.get("data").and_then(Value::as_str) else { return api_error("content missing") };
        match tokio::fs::write(env_path(), content).await { Ok(()) => Value::Null, Err(error) => api_error(error) }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_images_and_videos_can_be_wallpapers() {
        assert!(is_media("a/b.PNG") && is_media("v.webm") && !is_media("a.mp3") && !is_media("x"));
    }
}
