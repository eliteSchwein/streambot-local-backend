//! Macro system: loading, interpolation, conditions and execution.
pub mod api_request;
pub mod auto;
pub mod color;
pub mod condition;
pub mod context;
pub mod editor;
pub mod engine;
pub mod files;
pub mod format;
pub mod js;
pub mod keyboard;
pub mod store;
pub mod tasks;
pub mod template;
pub mod variable;

pub use engine::{cancel_event, register_task, spawn_trigger, trigger};

use crate::{abstracts::api::{api_error, FnApi}, server::apis::register};
use serde_json::{json, Map, Value};

pub async fn init() {
    tasks::register();
    auto::register_task();
    store::load().await;
}

pub fn register_apis() -> Result<(), String> {
    files::register_apis()?;
    auto::register_apis()?;
    editor::register_apis()?;
    register(FnApi::post("macro", "trigger_macro", |data| async move {
        let Some(name) = data.get("macro").and_then(Value::as_str).filter(|name| !name.is_empty()).map(str::to_owned) else {
            return api_error("missing macro");
        };
        if store::get_or_load(&name).await.is_none() { return api_error("macro not found"); }
        let event_uuid = data.get("eventUuid").or_else(|| data.get("variables").and_then(|v| v.get("eventUuid")))
            .filter(|v| !v.is_null())
            .map(template::to_js_string)
            .unwrap_or_else(|| format!("api_macro_{}", uuid::Uuid::new_v4()));
        let mut variables = match data.get("variables") { Some(Value::Object(map)) => map.clone(), _ => Map::new() };
        variables.insert("eventUuid".into(), Value::String(event_uuid.clone()));
        trigger(&name, variables).await;
        json!({"success": true, "eventUuid": event_uuid, "interaction": null})
    }))?;
    Ok(())
}
