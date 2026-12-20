//! Domain-independent macro task channels.
//! Domain channels (obs, twitch, music, ...) are registered by their modules.
use super::{engine, js};
use crate::{abstracts::macro_task::{MacroTask, TaskFuture, Variables}, config::file::config_root, internal::log, server::registry};
use serde_json::{json, Value};
use std::time::Duration;

/// `channel: macro` runs the macro named by `method` with a copy of the variables.
pub struct MacroMacroTask;
impl MacroTask for MacroMacroTask {
    fn channel(&self) -> &'static str { "macro" }
    fn handle<'a>(&'a self, method: &'a str, _data: Value, variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            if !super::store::is_present(method) && super::store::get_or_load(method).await.is_none() {
                log::warn(&format!("macro task skipped, macro not found: {method}"));
                return Ok(());
            }
            engine::trigger(method, variables.snapshot()).await;
            Ok(())
        })
    }
}

/// `channel: websocket` broadcasts `data` as notification `method`.
pub struct WebsocketMacroTask;
impl MacroTask for WebsocketMacroTask {
    fn channel(&self) -> &'static str { "websocket" }
    fn handle<'a>(&'a self, method: &'a str, data: Value, _variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            log::regular(&format!("trigger websocket: {method}"));
            registry::notify(method, data);
            Ok(())
        })
    }
}

fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn key(data: &Value) -> Option<String> {
    data.get("key").and_then(Value::as_str).filter(|key| !key.is_empty()).map(str::to_owned)
}

/// Handler for `function` methods owned by other modules (tts, music, twitch ...).
pub type FunctionHandler = std::sync::Arc<dyn for<'a> Fn(Value, &'a Variables) -> TaskFuture<'a> + Send + Sync>;

static FUNCTIONS: std::sync::OnceLock<std::sync::RwLock<std::collections::HashMap<&'static str, FunctionHandler>>> = std::sync::OnceLock::new();

/// Lets a domain module provide a `function: <method>` without this module depending on it.
pub fn register_function(method: &'static str, handler: impl for<'a> Fn(Value, &'a Variables) -> TaskFuture<'a> + Send + Sync + 'static) {
    FUNCTIONS.get_or_init(Default::default).write().unwrap_or_else(|e| e.into_inner())
        .insert(method, std::sync::Arc::new(handler));
}

/// `channel: function` (TS FunctionMacroTask).
pub struct FunctionMacroTask;
impl MacroTask for FunctionMacroTask {
    fn channel(&self) -> &'static str { "function" }
    fn handle<'a>(&'a self, method: &'a str, data: Value, variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            log::regular(&format!("trigger function: {method}"));
            match method {
                "random" => {
                    let (Some(min), Some(max)) = (data.get("min").and_then(number), data.get("max").and_then(number)) else {
                        log::warn("random requires min and max");
                        return Ok(());
                    };
                    let Some(key) = key(&data) else { log::warn("random requires key"); return Ok(()) };
                    let value = (rand::random::<f64>() * (max - min + 1.0)).floor() + min;
                    variables.set(key.clone(), serde_json::Number::from_f64(value).map(Value::Number).unwrap_or(Value::Null));
                    log::regular(&format!("random {key}={value} ({min}-{max})"));
                }
                "random_color" => {
                    let Some(key) = key(&data) else { log::warn("random_color requires key"); return Ok(()) };
                    let value = format!("#{:06X}", rand::random::<u32>() & 0xFF_FFFF);
                    log::regular(&format!("random_color {key}={value}"));
                    variables.set(key, Value::String(value));
                }
                "dump_variables" => {
                    let directory = config_root().join("assets");
                    tokio::fs::create_dir_all(&directory).await?;
                    let path = directory.join("dumped_variables.json");
                    let mut content = serde_json::to_string_pretty(&variables.to_value())?;
                    content.push('\n');
                    tokio::fs::write(&path, content).await?;
                    log::regular(&format!("dumped macro variables to {}", path.display()));
                }
                "sleep" => {
                    let millis = data.get("time").and_then(number).unwrap_or(0.0);
                    if millis > 0.0 { tokio::time::sleep(Duration::from_millis(millis as u64)).await; }
                }
                other => {
                    let handler = FUNCTIONS.get().and_then(|functions| functions.read().unwrap_or_else(|e| e.into_inner()).get(other).cloned());
                    match handler {
                        Some(handler) => handler(data, variables).await?,
                        None => log::warn(&format!("unknown function: {other}")),
                    }
                }
            }
            Ok(())
        })
    }
}

/// Path below the assets folder (TS `normalizeAssetReadPath`): no leading slash, `..` is refused.
fn asset_path(input: &str) -> anyhow::Result<String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in input.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|last| *last != "..") => { parts.pop(); }
            other => parts.push(other),
        }
    }
    if parts.contains(&"..") { anyhow::bail!("invalid asset path"); }
    Ok(parts.join("/"))
}

/// `channel: file` (TS FileMacroTask): `read_folder` lists the files of a folder in `assets`.
pub struct FileMacroTask;
impl MacroTask for FileMacroTask {
    fn channel(&self) -> &'static str { "file" }
    fn handle<'a>(&'a self, method: &'a str, data: Value, variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            log::regular(&format!("trigger file: {method}"));
            if method != "read_folder" { log::warn(&format!("invalid file method: {method}")); return Ok(()); }
            let given = data.get("path").filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default();
            let relative = asset_path(&given)?;
            let key = data.get("key").filter(|v| !v.is_null()).map_or("files".to_owned(), js::to_string);
            let extension = data.get("fileExtension").filter(|v| !v.is_null()).or_else(|| data.get("file_extension")).map(js::to_string).unwrap_or_default().trim().to_lowercase();
            let extension = if extension.is_empty() || extension.starts_with('.') { extension } else { format!(".{extension}") };
            let directory = config_root().join("assets").join(&relative);
            match tokio::fs::metadata(&directory).await {
                Err(_) => { log::warn(&format!("file read_folder asset path not found: {given}")); variables.set(key, json!([])); return Ok(()); }
                Ok(meta) if !meta.is_dir() => { log::warn(&format!("file read_folder asset path is not a directory: {given}")); variables.set(key, json!([])); return Ok(()); }
                Ok(_) => {}
            }
            let mut files = Vec::new();
            let mut entries = tokio::fs::read_dir(&directory).await?;
            while let Some(entry) = entries.next_entry().await? {
                if !entry.file_type().await?.is_file() { continue; }
                let name = entry.file_name().to_string_lossy().into_owned();
                let ext = std::path::Path::new(&name).extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default();
                if !extension.is_empty() && format!(".{ext}").to_lowercase() != extension { continue; }
                let path = if relative.is_empty() { name.clone() } else { format!("{relative}/{name}") };
                files.push((name, path, ext));
            }
            // `localeCompare`: case-insensitive first, lowercase before uppercase on ties
            files.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()).then_with(|| b.0.cmp(&a.0)));
            log::regular(&format!("file read_folder {key}={} file(s)", files.len()));
            variables.set(key, Value::Array(files.into_iter().map(|(name, path, extension)| json!({"name": name, "path": path, "extension": extension})).collect()));
            Ok(())
        })
    }
}

/// `channel: webhook` (TS WebhookMacroTask): sends `content` to `url` with the method of the task.
pub struct WebhookMacroTask;
impl MacroTask for WebhookMacroTask {
    fn channel(&self) -> &'static str { "webhook" }
    fn handle<'a>(&'a self, method: &'a str, data: Value, _variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            log::regular("send webhook");
            let Some(url) = data.get("url").filter(|url| js::truthy(url)).map(js::to_string) else { log::warn("webhook requires url"); return Ok(()); };
            let method = if method.is_empty() { "POST".to_owned() } else { method.to_uppercase() };
            let mut request = reqwest::Client::new().request(method.parse()?, url).header("Content-Type", "application/json");
            if let Some(Value::Object(headers)) = data.get("headers") {
                for (name, value) in headers { request = request.header(name, js::to_string(value)); }
            }
            let content = data.get("content").filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default();
            request.body(content).send().await?;
            Ok(())
        })
    }
}

pub fn register() {
    engine::register_task(MacroMacroTask);
    engine::register_task(WebsocketMacroTask);
    engine::register_task(FunctionMacroTask);
    engine::register_task(super::variable::VariableMacroTask);
    engine::register_task(super::format::FormatMacroTask);
    engine::register_task(super::api_request::ApiRequestMacroTask);
    engine::register_task(super::color::ColorConverterMacroTask);
    engine::register_task(FileMacroTask);
    engine::register_task(WebhookMacroTask);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_paths() {
        assert_eq!(asset_path("/sounds//a/./b").unwrap(), "sounds/a/b");
        assert_eq!(asset_path("a/../b").unwrap(), "b");
        assert_eq!(asset_path(".").unwrap(), "");
        assert!(asset_path("../etc").is_err());
        assert!(asset_path("a/../../etc").is_err());
    }
}
