//! The `obs` macro channel (TS OBSMacroTask): any OBS request by name, plus the helpers
//! `reload_browser_sources`, `transition_source_filter`, the screenshots and `set_media_path`.
use super::{send, socket};
use crate::{abstracts::macro_task::{MacroTask, TaskFuture, Variables}, internal::log, macros::{self, js}};
use anyhow::{anyhow, Context};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Map, Value};
use std::time::{Duration, Instant};

pub fn register_task() { macros::register_task(ObsMacroTask); }

fn text(data: &Value, key: &str) -> String { data.get(key).filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default().trim().to_owned() }

/// JS `isPlainObject` of the TS helper.
fn is_object(value: &Value) -> bool { value.is_object() }

/// Settings `base` with `overlay` on top; objects merge recursively.
fn merge_settings(base: &Value, overlay: &Value) -> Value {
    let (Value::Object(base), Value::Object(overlay)) = (base, overlay) else { return overlay.clone() };
    let mut result = base.clone();
    for (key, value) in overlay {
        let merged = match result.get(key) { Some(existing) if is_object(value) && is_object(existing) => merge_settings(existing, value), _ => value.clone() };
        result.insert(key.clone(), merged);
    }
    Value::Object(result)
}

/// Settings between `start` and `end`; numbers blend, objects blend per key, anything else switches at the end.
fn interpolate(start: &Value, end: &Value, progress: f64) -> Value {
    if let (Some(a), Some(b)) = (start.as_f64(), end.as_f64()) { return js::number(a + (b - a) * progress); }
    if is_object(start) || is_object(end) {
        let empty = Map::new();
        let (a, b) = (start.as_object().unwrap_or(&empty), end.as_object().unwrap_or(&empty));
        let mut result = Map::new();
        for key in a.keys().chain(b.keys().filter(|key| !a.contains_key(*key))) {
            let value = match (a.get(key), b.get(key)) {
                (Some(from), None) => from.clone(),
                (None, Some(to)) => to.clone(),
                (Some(from), Some(to)) => interpolate(from, to, progress),
                (None, None) => continue,
            };
            result.insert(key.clone(), value);
        }
        return Value::Object(result);
    }
    if progress >= 1.0 { end.clone() } else { start.clone() }
}

pub struct ObsMacroTask;
impl MacroTask for ObsMacroTask {
    fn channel(&self) -> &'static str { "obs" }
    fn handle<'a>(&'a self, method: &'a str, data: Value, variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            let mut data = data.as_object().cloned().unwrap_or_default();
            let connection = ["connection", "obs", "target"].iter().find_map(|key| data.get(*key).filter(|v| !v.is_null())).map_or("default".to_owned(), js::to_string);
            log::regular(&format!("trigger obs ({connection}): {method}"));
            for key in ["connection", "obs", "target"] { data.remove(key); }
            let data = Value::Object(data);
            match method {
                "reload_browser_sources" => super::reload_browsers(&connection).await.map_err(Into::into),
                "transition_source_filter" => transition_source_filter(&data, &connection).await,
                "GetSourceScreenshot" => {
                    if text(&data, "sourceName").is_empty() { log::warn("obs source screenshot requires sourceName"); return Ok(()); }
                    capture_screenshot(&data, &connection, variables).await
                }
                "get_output_screenshot" => output_screenshot(&data, &connection, variables).await,
                "set_media_path" => set_media_path(&data, &connection).await,
                _ => send(method, Some(data), &connection).await.map(|_| ()).map_err(Into::into),
            }
        })
    }
}

async fn connected_socket(connection: &str) -> Option<std::sync::Arc<super::protocol::ObsSocket>> {
    let socket = socket(connection);
    if socket.is_none() { log::warn(&format!("obs {connection} is currently not connected")); }
    socket
}

async fn output_screenshot(data: &Value, connection: &str, variables: &Variables) -> anyhow::Result<()> {
    let Some(socket) = connected_socket(connection).await else { return Ok(()) };
    log::regular(&format!("obs ({connection}): resolving current program scene for output screenshot"));
    let scene = socket.call("GetCurrentProgramScene", None).await?;
    let name = text(&scene, "currentProgramSceneName");
    if name.is_empty() { log::warn(&format!("obs {connection} did not return a current program scene")); return Ok(()); }
    let mut data = data.as_object().cloned().unwrap_or_default();
    data.insert("sourceName".into(), json!(name));
    capture_screenshot(&Value::Object(data), connection, variables).await
}

/// The screenshot request: no result variable and no empty size or quality.
fn screenshot_request(data: &Value, format: &str) -> Value {
    let mut request = data.as_object().cloned().unwrap_or_default();
    request.insert("imageFormat".into(), json!(format));
    request.remove("resultVariable");
    for key in ["imageWidth", "imageHeight", "imageCompressionQuality"] {
        if request.get(key).is_some_and(|v| v.is_null() || v.as_str() == Some("")) { request.remove(key); }
    }
    Value::Object(request)
}

/// The base64 payload of a `data:image/...;base64,` URL.
fn image_payload(image: &str) -> Option<&str> {
    let rest = image.strip_prefix("data:image/")?;
    let (kind, payload) = rest.split_once(";base64,")?;
    (!kind.is_empty() && !kind.contains(';') && !payload.is_empty()).then_some(payload)
}

async fn capture_screenshot(data: &Value, connection: &str, variables: &Variables) -> anyhow::Result<()> {
    let Some(socket) = connected_socket(connection).await else { return Ok(()) };
    let result_variable = Some(text(data, "resultVariable")).filter(|v| !v.is_empty()).unwrap_or_else(|| "screenshot".to_owned());
    let format = Some(text(data, "imageFormat").to_lowercase()).filter(|v| !v.is_empty()).unwrap_or_else(|| "png".to_owned());
    let response = socket.call("GetSourceScreenshot", Some(screenshot_request(data, &format))).await?;
    let Some(payload) = response["imageData"].as_str().and_then(image_payload) else {
        log::warn(&format!("obs {connection} returned invalid screenshot image data"));
        return Ok(());
    };
    let bytes = STANDARD.decode(payload).context("screenshot is not valid base64")?;
    let extension = if format == "jpeg" { "jpg" } else { &format };
    let path = std::env::temp_dir().join(format!("streambot-obs-screenshot-{}.{extension}", uuid::Uuid::new_v4()));
    tokio::fs::write(&path, bytes).await?;
    let path = path.to_string_lossy().into_owned();
    variables.set(result_variable.clone(), json!(path));
    log::regular(&format!("obs screenshot saved to {path} -> {result_variable}"));
    Ok(())
}

/// The input settings that point a source kind at a media file or URL; `None` when the kind is unknown.
fn media_settings(kind: &str, path: &str, setting_key: &str) -> Option<Value> {
    let is_url = path.find("://").is_some_and(|at| at > 0 && path.as_bytes()[0].is_ascii_alphabetic()
        && path[..at].chars().all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))) && !path.to_ascii_lowercase().starts_with("file://");
    if kind.starts_with("ffmpeg_source") {
        Some(if is_url { json!({"is_local_file": false, "input": path}) } else { json!({"is_local_file": true, "local_file": path}) })
    } else if kind.starts_with("image_source") {
        Some(json!({"file": path}))
    } else if kind.starts_with("vlc_source") {
        Some(json!({"playlist": [{"value": path, "hidden": false, "selected": false}]}))
    } else if kind.starts_with("slideshow") {
        Some(json!({"files": [{"value": path, "hidden": false, "selected": false}]}))
    } else if !setting_key.is_empty() {
        Some(json!({setting_key: path}))
    } else {
        None
    }
}

async fn set_media_path(data: &Value, connection: &str) -> anyhow::Result<()> {
    let (input, path) = (text(data, "inputName"), text(data, "path"));
    if input.is_empty() || path.is_empty() { log::warn("obs set media path requires inputName and path"); return Ok(()); }
    let Some(socket) = connected_socket(connection).await else { return Ok(()) };
    let current = socket.call("GetInputSettings", Some(json!({"inputName": input}))).await?;
    let kind = text(&current, "inputKind");
    let Some(settings) = media_settings(&kind, &path, &text(data, "settingKey")) else {
        log::warn(&format!("obs set media path: unsupported input kind \"{kind}\" for {input} (set settingKey to override)"));
        return Ok(());
    };
    socket.call("SetInputSettings", Some(json!({"inputName": input, "inputSettings": settings, "overlay": true}))).await?;
    log::regular(&format!("obs ({connection}): {input} media path -> {path}"));
    let restart = data.get("restart") == Some(&json!(true)) || data.get("restart").and_then(Value::as_str) == Some("true");
    if restart && (kind.starts_with("ffmpeg_source") || kind.starts_with("vlc_source")) {
        socket.call("TriggerMediaInputAction", Some(json!({"inputName": input, "mediaAction": "OBS_WEBSOCKET_MEDIA_INPUT_ACTION_RESTART"}))).await?;
    }
    Ok(())
}

async fn transition_source_filter(data: &Value, connection: &str) -> anyhow::Result<()> {
    let (source, filter) = (text(data, "sourceName"), text(data, "filterName"));
    if source.is_empty() || filter.is_empty() { log::warn("obs filter transition requires sourceName and filterName"); return Ok(()); }
    // An unusable duration is a transition without animation (TS looped forever on NaN).
    let seconds = Some(data.get("duration").filter(|v| !v.is_null()).map_or(1.0, js::to_number)).filter(|s| s.is_finite()).map_or(0.0, |s| s.max(0.0));
    let configured = |key: &str| data.get(key).filter(|v| is_object(v)).cloned().unwrap_or_else(|| json!({}));
    let Some(socket) = connected_socket(connection).await else { return Ok(()) };
    let current = socket.call("GetSourceFilter", Some(json!({"sourceName": source, "filterName": filter}))).await?;
    let current = current.get("filterSettings").filter(|s| is_object(s)).cloned().unwrap_or_else(|| json!({}));
    let start = merge_settings(&current, &configured("start"));
    let end = merge_settings(&start, &configured("end"));
    let set_settings = |settings: Value| socket.call("SetSourceFilterSettings", Some(json!({"sourceName": source, "filterName": filter, "filterSettings": settings, "overlay": false})));

    socket.call("SetSourceFilterEnabled", Some(json!({"sourceName": source, "filterName": filter, "filterEnabled": true}))).await?;
    set_settings(start.clone()).await?;
    if seconds <= 0.0 { set_settings(end).await?; return Ok(()); }

    let duration = Duration::from_secs_f64(seconds);
    let frame = Duration::from_secs_f64(1.0 / 60.0);
    let started = Instant::now();
    loop {
        let elapsed = started.elapsed();
        let progress = (elapsed.as_secs_f64() / duration.as_secs_f64()).min(1.0);
        set_settings(interpolate(&start, &end, progress)).await.map_err(|e| anyhow!(e))?;
        if progress >= 1.0 { return Ok(()); }
        tokio::time::sleep(frame.min(duration.saturating_sub(elapsed))).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_merge_and_blend() {
        let base = json!({"a": {"x": 1, "y": 2}, "b": 1, "text": "from"});
        let overlay = json!({"a": {"y": 5}, "c": 3});
        assert_eq!(merge_settings(&base, &overlay), json!({"a": {"x": 1, "y": 5}, "b": 1, "text": "from", "c": 3}));
        assert_eq!(interpolate(&json!({"a": 0, "n": {"v": 10}, "s": "a", "only_start": 1}), &json!({"a": 10, "n": {"v": 20}, "s": "b", "only_end": 2}), 0.5),
            json!({"a": 5, "n": {"v": 15}, "s": "a", "only_start": 1, "only_end": 2}));
        assert_eq!(interpolate(&json!("a"), &json!("b"), 1.0), "b");
    }

    #[test]
    fn media_settings_follow_the_source_kind() {
        assert_eq!(media_settings("ffmpeg_source", "/v.mp4", ""), Some(json!({"is_local_file": true, "local_file": "/v.mp4"})));
        assert_eq!(media_settings("ffmpeg_source", "https://x/v.mp4", ""), Some(json!({"is_local_file": false, "input": "https://x/v.mp4"})));
        assert_eq!(media_settings("ffmpeg_source", "file:///v.mp4", ""), Some(json!({"is_local_file": true, "local_file": "file:///v.mp4"})));
        assert_eq!(media_settings("image_source", "/i.png", ""), Some(json!({"file": "/i.png"})));
        assert_eq!(media_settings("slideshow_v2", "/i.png", ""), Some(json!({"files": [{"value": "/i.png", "hidden": false, "selected": false}]})));
        assert_eq!(media_settings("custom", "/i", "target"), Some(json!({"target": "/i"})));
        assert_eq!(media_settings("custom", "/i", ""), None);
    }

    #[test]
    fn screenshots_need_an_image_data_url() {
        assert_eq!(image_payload("data:image/png;base64,AAAA"), Some("AAAA"));
        assert_eq!(image_payload("data:text/plain;base64,AAAA"), None);
        assert_eq!(image_payload("data:image/png;base64,"), None);
        let request = screenshot_request(&json!({"sourceName": "s", "resultVariable": "r", "imageWidth": "", "imageHeight": null, "imageCompressionQuality": 50}), "png");
        assert_eq!(request, json!({"sourceName": "s", "imageCompressionQuality": 50, "imageFormat": "png"}));
    }
}
