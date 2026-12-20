//! Domain-independent macro task channels.
//! Domain channels (obs, twitch, music, ...) are registered by their modules.
use super::engine;
use crate::{abstracts::macro_task::{MacroTask, TaskFuture, Variables}, config::file::config_root, internal::log, server::registry};
use serde_json::Value;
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

pub fn register() {
    engine::register_task(MacroMacroTask);
    engine::register_task(WebsocketMacroTask);
    engine::register_task(FunctionMacroTask);
    engine::register_task(super::variable::VariableMacroTask);
    engine::register_task(super::format::FormatMacroTask);
}
