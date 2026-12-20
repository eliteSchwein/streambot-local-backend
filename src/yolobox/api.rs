//! `yolobox/execute` and `yolobox/toggle` (TS `api/Yolobox/*`).
use crate::{abstracts::api::{api_error, FnApi}, integrations, macros::js, server::apis::register};
use serde_json::{json, Value};

pub fn register_apis() -> Result<(), String> {
    register(FnApi::post("yolobox/execute", "execute_yolobox", |data| async move {
        if !data.get("orderID").is_some_and(js::truthy) { return api_error("Order ID is required"); }
        if !data.get("data").is_some_and(js::truthy) { return api_error("Data is required"); }
        super::send_command(&data);
        Value::Null
    }))?;
    register(FnApi::post("yolobox/toggle", "yolobox_toggle", |data| async move {
        // `Boolean(data.enabled ?? data.enable)`: any non-empty text, even "false", is on.
        let enabled = ["enabled", "enable"].iter().find_map(|key| data.get(*key).filter(|value| !value.is_null())).is_some_and(js::truthy);
        if let Err(error) = integrations::set_yolobox_enabled(enabled).await { return api_error(error); }
        if enabled { super::connect().await; } else { super::disconnect().await; }
        json!({"status": "okay", "enabled": enabled})
    }))
}
