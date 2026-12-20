//! Small overlay controls: `toggle_element` (TS ToggleElementApi), the test mode (VisibleHelper,
//! ToggleTestOverlayModeApi) and `effect/get` (EffectHelper `getActiveEffect`).
use crate::{abstracts::api::{api_error, FnApi}, internal::log, macros::js, server::{apis::register, registry}};
use serde_json::{json, Value};
use std::time::Duration;

pub fn register_apis() -> Result<(), String> {
    register(FnApi::post("toggle_element", "toggle_element", |data| async move {
        let field = |key: &str| data.get(key).filter(|v| js::truthy(v));
        let Some(state) = field("state") else { return api_error("missing state") };
        let Some(target) = field("target") else { return api_error("missing target") };
        // TS calls `data.state()` here, which always throws; the states below are what it means to do.
        let payload = match js::to_string(state).as_str() {
            "enable" => json!({"target": target, "action": "enable"}),
            "disable" => json!({"target": target, "action": "disable"}),
            "toggle" => json!({"target": target}),
            _ => return api_error("method invalid"),
        };
        registry::notify("notify_toggle_element", payload);
        Value::Null
    }))?;
    register(FnApi::post("overlay/test_mode", "toggle_test_mode", |data| async move {
        let active = data.get("active").is_some_and(js::truthy);
        log::notice(&format!("toggle test mode: {}", if active { "on" } else { "off" }));
        registry::notify("notify_test_mode", json!({"active": active}));
        // TS `sendUpdate()`: leaving the test mode shows the real states again.
        if !active { tokio::time::sleep(Duration::from_millis(250)).await; crate::server::websocket::resend_all(); }
        Value::Null
    }))?;
    register(FnApi::get("effect/get", "effect", |_| async move { json!({"enabled": false, "target": "123", "effect": ""}) }))
}

/// The initial state of the test mode.
pub fn init() { registry::notify("notify_test_mode", json!({"active": false})); }
