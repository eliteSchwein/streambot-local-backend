//! The `yolobox` macro channel (TS `YoloboxMacroTask`): readable methods that become the orders of
//! the device. Values are template-filled once more, like TS, against the task data and the variables.
use crate::{abstracts::macro_task::{MacroTask, TaskFuture, Variables}, internal::log, macros::{js, template::fill}};
use serde_json::{json, Value};

struct YoloboxMacroTask;

pub fn register_task() { crate::macros::register_task(YoloboxMacroTask); }

/// `Math.max` / `Math.min` of JS: NaN wins.
fn max(a: f64, b: f64) -> f64 { if a.is_nan() || b.is_nan() { f64::NAN } else { a.max(b) } }
fn min(a: f64, b: f64) -> f64 { if a.is_nan() || b.is_nan() { f64::NAN } else { a.min(b) } }

/// `a ?? b`: the first value that is not null/undefined.
fn coalesce<'a>(values: &[Option<&'a Value>]) -> Option<&'a Value> { values.iter().flatten().find(|value| !value.is_null()).copied() }

struct Run<'a> { data: &'a Value, template: Value, yolobox: Value }

impl Run<'_> {
    fn filled(&self, value: Option<&Value>) -> String { fill(&value.filter(|value| !value.is_null()).map(js::to_string).unwrap_or_default(), &self.template) }

    fn text(&self, key: &str) -> String { self.filled(self.data.get(key)).trim().to_owned() }

    /// `number(value, fallback)`: `Number("")` is 0, so an empty value is 0, not the fallback.
    fn number(&self, key: &str, fallback: Option<f64>) -> Option<f64> {
        let parsed = js::to_number(&Value::String(self.filled(self.data.get(key))));
        if parsed.is_finite() { Some(parsed) } else { fallback }
    }

    fn boolean(&self, key: &str, fallback: bool) -> bool {
        if let Some(Value::Bool(flag)) = self.data.get(key) { return *flag; }
        match self.text(key).to_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => fallback,
        }
    }

    fn list(&self, key: &str) -> Vec<Value> { self.yolobox.get(key).and_then(Value::as_array).cloned().unwrap_or_default() }

    /// The mixer entry `id` names, if the device reported it.
    fn mixer(&self, id: &str) -> Value { self.list("MixerList").into_iter().find(|entry| js::to_string(&entry["id"]) == id).unwrap_or(Value::Null) }
}

fn send(order: &str, data: Value) { super::send_command(&json!({"orderID": order, "data": data})); }

/// The mixer order of the `set_audio*` methods, from the current mixer entry and overrides.
fn mixer_order(id: &str, current: &Value, selected: Option<bool>, volume: Option<f64>, afv: Option<bool>, delay: Option<f64>) {
    let field = |key: &str, fallback: Value| coalesce(&[current.get(key)]).cloned().unwrap_or(fallback);
    let afv_current = coalesce(&[current.get("AFV"), current.get("afv")]).cloned().unwrap_or(json!(false));
    send("order_mixer_change", json!({
        "id": id,
        "isSelected": selected.map_or_else(|| field("isSelected", json!(true)), |selected| json!(selected)),
        "volume": volume.map_or_else(|| field("volume", json!(1)), js::number),
        "AFV": afv.map_or(afv_current, |afv| json!(afv)),
        "delayTime": delay.map_or_else(|| field("delayTime", json!(0)), js::number),
    }));
}

/// Changes of the overlay layers: `all` goes through every layer, skipping those already in the state.
fn material_change(run: &Run<'_>, id: &str, selected: bool, extra: Option<&Value>) {
    let layers = run.list("MaterialList");
    if id == "all" {
        for layer in &layers {
            if layer.get("isSelected") == Some(&json!(selected)) { continue; }
            send("order_material_change", json!({"id": layer["id"], "isSelected": selected}));
        }
        return;
    }
    let layer = layers.iter().find(|entry| js::to_string(&entry["id"]) == id);
    if layer.is_some_and(|layer| layer.get("isSelected") == Some(&json!(selected))) { return; }
    let mut order = extra.and_then(Value::as_object).cloned().unwrap_or_default();
    order.insert("id".into(), json!(id));
    order.insert("isSelected".into(), json!(selected));
    send("order_material_change", Value::Object(order));
}

fn handle(method: &str, data: &Value, variables: &Variables) {
    log::regular(&format!("send yolobox command: {method}"));
    let mut template = data.as_object().cloned().unwrap_or_default();
    template.insert("variables".into(), variables.to_value());
    let run = Run { data, template: Value::Object(template), yolobox: super::get_data() };
    let require_id = || { let id = run.text("id"); if id.is_empty() { log::warn(&format!("yolobox {method} requires an id")); None } else { Some(id) } };

    match method {
        "switch_video_source" => { if let Some(id) = require_id() { send("order_director_change", json!({"id": id, "isSelected": true})); } }
        "set_overlay" => { if let Some(id) = require_id() { material_change(&run, &id, run.boolean("isSelected", true), None); } }
        "set_audio_volume" => {
            let Some(id) = require_id() else { return };
            let current = run.mixer(&id);
            let fallback = coalesce(&[current.get("volume")]).map_or(1.0, js::to_number);
            let volume = max(0.0, min(1.0, run.number("volume", Some(fallback)).unwrap_or(1.0)));
            mixer_order(&id, &current, None, Some(volume), None, None);
        }
        "set_audio_muted" => { if let Some(id) = require_id() { mixer_order(&id, &run.mixer(&id), Some(!run.boolean("muted", true)), None, None, None); } }
        "set_audio_delay" => {
            let Some(id) = require_id() else { return };
            let current = run.mixer(&id);
            let fallback = coalesce(&[current.get("delayTime")]).map_or(0.0, js::to_number);
            let delay = max(0.0, run.number("delayTime", Some(fallback)).unwrap_or(0.0));
            mixer_order(&id, &current, None, None, None, Some(delay));
        }
        "set_audio_afv" => { if let Some(id) = require_id() { mixer_order(&id, &run.mixer(&id), None, None, Some(run.boolean("AFV", false)), None); } }
        // Compatibility with older combined audio macros.
        "set_audio" => {
            let Some(id) = require_id() else { return };
            let current = run.mixer(&id);
            let truthy = |key: &str| coalesce(&[current.get(key)]).is_none_or(js::truthy);
            let selected = run.boolean("isSelected", truthy("isSelected"));
            let volume = max(0.0, min(1.0, run.number("volume", Some(coalesce(&[current.get("volume")]).map_or(1.0, js::to_number))).unwrap_or(1.0)));
            let afv_current = coalesce(&[current.get("AFV"), current.get("afv")]).is_some_and(js::truthy);
            let delay = max(0.0, run.number("delayTime", Some(coalesce(&[current.get("delayTime")]).map_or(0.0, js::to_number))).unwrap_or(0.0));
            mixer_order(&id, &current, Some(selected), Some(volume), Some(run.boolean("AFV", afv_current)), Some(delay));
        }
        "set_live_status" => {
            let status = run.text("status");
            if status != "start" && status != "stop" { return log::warn("yolobox set_live_status requires status start or stop"); }
            send("order_live_status", json!({"status": status}));
        }
        // Raw orders of the frontend, kept for existing macros.
        "order_director_change" | "order_mixer_change" | "order_live_status" => send(method, data.clone()),
        "order_material_change" => material_change(&run, &run.text("id"), run.boolean("isSelected", false), Some(data)),
        _ => log::warn(&format!("invalid yolobox method: {method}")),
    }
}

impl MacroTask for YoloboxMacroTask {
    fn channel(&self) -> &'static str { "yolobox" }
    fn handle<'a>(&'a self, method: &'a str, data: Value, variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move { handle(method, &data, variables); Ok(()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::integrations::TEST_SERIAL;
    use serde_json::Map;

    async fn run(method: &str, data: Value, device: Value) -> Vec<Value> {
        let mut orders = super::super::fake_connected(device);
        YoloboxMacroTask.handle(method, data, &Variables::new(Map::from_iter([("camera".to_owned(), json!("cam2"))]))).await.unwrap();
        let mut sent = Vec::new();
        while let Ok(order) = orders.try_recv() { sent.push(serde_json::from_str(&order).unwrap()); }
        sent
    }

    fn mixer() -> Value { json!({"MixerList": [{"id": 7, "isSelected": false, "volume": 0.4, "afv": true, "delayTime": 30}], "MaterialList": [{"id": 1, "isSelected": true}, {"id": 2, "isSelected": false}]}) }

    #[tokio::test]
    async fn sources_overlays_and_live_status() {
        let _serial = TEST_SERIAL.lock().await;
        assert_eq!(run("switch_video_source", json!({"id": " ${variables.camera} "}), json!({})).await, [json!({"orderID": "order_director_change", "data": {"id": "cam2", "isSelected": true}})]);
        assert!(run("switch_video_source", json!({"id": "  "}), json!({})).await.is_empty());
        assert_eq!(run("set_overlay", json!({"id": "all"}), mixer()).await, [json!({"orderID": "order_material_change", "data": {"id": 2, "isSelected": true}})]);
        assert_eq!(run("set_overlay", json!({"id": "1", "isSelected": "off"}), mixer()).await, [json!({"orderID": "order_material_change", "data": {"id": "1", "isSelected": false}})]);
        assert!(run("set_overlay", json!({"id": "1"}), mixer()).await.is_empty(), "already selected");
        assert_eq!(run("order_material_change", json!({"id": "2", "isSelected": true, "extra": 1}), mixer()).await, [json!({"orderID": "order_material_change", "data": {"id": "2", "isSelected": true, "extra": 1}})]);
        assert_eq!(run("set_live_status", json!({"status": "start"}), json!({})).await, [json!({"orderID": "order_live_status", "data": {"status": "start"}})]);
        assert!(run("set_live_status", json!({"status": "pause"}), json!({})).await.is_empty());
        assert_eq!(run("order_mixer_change", json!({"id": 7, "volume": 1}), json!({})).await, [json!({"orderID": "order_mixer_change", "data": {"id": 7, "volume": 1}})]);
        assert!(run("nonsense", json!({}), json!({})).await.is_empty());
    }

    #[tokio::test]
    async fn audio_orders_start_from_the_current_mixer_entry() {
        let _serial = TEST_SERIAL.lock().await;
        let data = |sent: Vec<Value>| sent[0]["data"].clone();
        assert_eq!(data(run("set_audio_volume", json!({"id": "7", "volume": "2"}), mixer()).await), json!({"id": "7", "isSelected": false, "volume": 1, "AFV": true, "delayTime": 30}));
        assert_eq!(data(run("set_audio_volume", json!({"id": "7", "volume": "-3"}), mixer()).await)["volume"], 0);
        assert_eq!(data(run("set_audio_volume", json!({"id": "7", "volume": "x"}), mixer()).await)["volume"], 0.4);
        assert_eq!(data(run("set_audio_volume", json!({"id": "9", "volume": "x"}), mixer()).await), json!({"id": "9", "isSelected": true, "volume": 1, "AFV": false, "delayTime": 0}));
        // TS: an empty volume is Number("") = 0, not the fallback.
        assert_eq!(data(run("set_audio_volume", json!({"id": "7"}), mixer()).await)["volume"], 0);
        assert_eq!(data(run("set_audio_muted", json!({"id": "7"}), mixer()).await), json!({"id": "7", "isSelected": false, "volume": 0.4, "AFV": true, "delayTime": 30}));
        assert_eq!(data(run("set_audio_muted", json!({"id": "7", "muted": "no"}), mixer()).await)["isSelected"], true);
        assert_eq!(data(run("set_audio_delay", json!({"id": "7", "delayTime": -5}), mixer()).await)["delayTime"], 0);
        assert_eq!(data(run("set_audio_afv", json!({"id": "7"}), mixer()).await)["AFV"], false);
        assert_eq!(data(run("set_audio", json!({"id": "7", "volume": 0.9, "AFV": "yes"}), mixer()).await), json!({"id": "7", "isSelected": false, "volume": 0.9, "AFV": true, "delayTime": 0}), "the missing delayTime is Number(\"\") = 0 as well");
    }

    #[tokio::test]
    async fn nothing_is_sent_while_not_connected() {
        let _serial = TEST_SERIAL.lock().await;
        let mut orders = super::super::fake_connected(json!({}));
        super::super::client().connected = false;
        YoloboxMacroTask.handle("set_live_status", json!({"status": "stop"}), &Variables::default()).await.unwrap();
        assert!(orders.try_recv().is_err());
    }

    #[tokio::test]
    async fn the_apis_validate_and_toggle() {
        let _serial = TEST_SERIAL.lock().await;
        use crate::server::apis;
        crate::yolobox::api::register_apis().unwrap();
        let execute = apis::websocket("execute_yolobox").unwrap();
        assert_eq!(execute.handle(json!({"data": {}})).await, json!({"error": "Order ID is required"}));
        assert_eq!(execute.handle(json!({"orderID": "x"})).await, json!({"error": "Data is required"}));
        let mut orders = super::super::fake_connected(json!({}));
        assert_eq!(execute.handle(json!({"orderID": "x", "data": {"a": 1}})).await, Value::Null);
        assert_eq!(orders.try_recv().unwrap(), r#"{"orderID":"x","data":{"a":1}}"#);
    }
}
