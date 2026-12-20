//! OBS APIs (TS `api/Obs`).
use super::{connect, reload_browsers, scene_data, send};
use crate::{abstracts::api::{api_error, FnApi}, integrations, macros::js, server::apis::register};
use serde_json::{json, Value};

fn text(data: &Value, key: &str) -> Option<String> { data.get(key).filter(|v| !v.is_null()).map(js::to_string) }

fn name_of(data: &Value) -> String {
    Some(text(data, "name").unwrap_or_else(|| "default".to_owned()).trim().to_owned()).filter(|name| !name.is_empty()).unwrap_or_else(|| "default".to_owned())
}

pub fn register_apis() -> Result<(), String> {
    register(FnApi::get("obs/scenes", "obs_scenes", |_| async move { Value::Array(scene_data("default")) }))?;
    register(FnApi::post("obs", "obs_trigger_command", |data| async move {
        let Some(method) = text(&data, "method") else { return api_error("method missing") };
        let connection = ["connection", "obs_id"].iter().find_map(|key| text(&data, key)).unwrap_or_else(|| "default".to_owned());
        match send(&method, data.get("data").cloned(), &connection).await { Ok(_) => Value::Null, Err(error) => api_error(error) }
    }))?;
    register(FnApi::post("obs/set_scene", "obs_set_scene", |data| async move {
        let truthy = |key: &str| data.get(key).is_some_and(js::truthy);
        if !truthy("sceneUuid") && !truthy("sceneName") { return api_error("scene missing"); }
        // Both identifiers are sent as separate requests when both are given.
        for (key, field) in [("sceneName", "sceneName"), ("sceneUuid", "sceneUuid")] {
            if truthy(key) {
                if let Err(error) = send("SetCurrentProgramScene", Some(json!({field: data[key]})), "default").await { return api_error(error); }
            }
        }
        Value::Null
    }))?;
    register(FnApi::get("obs/reload_browsers", "obs_reload_browsers", |_| async move {
        match reload_browsers("default").await { Ok(()) => Value::Null, Err(error) => api_error(error) }
    }))?;
    register(FnApi::post("obs/add", "obs_add", |data| async move {
        let ip = text(&data, "ip").unwrap_or_default().trim().to_owned();
        let port = data.get("port").filter(|v| !v.is_null()).map_or(4455.0, js::to_number);
        let password = text(&data, "password").unwrap_or_default();
        if ip.is_empty() { return api_error("OBS ip is required"); }
        if !port.is_finite() || port <= 0.0 { return api_error("OBS port is invalid"); }
        if let Err(error) = integrations::add_obs(&name_of(&data), &ip, port, &password).await { return api_error(error); }
        connect().await;
        json!({"status": "okay"})
    }))?;
    register(FnApi::post("obs/remove", "obs_remove", |data| async move {
        if let Err(error) = integrations::remove_obs(&name_of(&data)).await { return api_error(error); }
        connect().await;
        json!({"status": "okay"})
    }))
}
