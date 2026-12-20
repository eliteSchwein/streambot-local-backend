//! Macro channels that forward their data to the overlay as a one-shot notification:
//! `effect` (TS EffectMacroTask), `animation` (AnimationMacroTask) and `overlay_variable`
//! (OverlayVariableMacroTask).
use crate::{abstracts::macro_task::{MacroTask, TaskFuture, Variables}, internal::log, macros::{js, register_task}, server::registry};
use serde_json::{json, Map, Value};

/// `data[a] ?? data[b] ?? ...`
fn first<'a>(data: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|key| data.get(key).filter(|value| !value.is_null()))
}

/// An object from the entries that are defined (JS drops `undefined` properties when serialising).
fn object<const N: usize>(entries: [(&str, Option<Value>); N]) -> Value {
    Value::Object(entries.into_iter().filter_map(|(key, value)| Some((key.to_owned(), value?))).collect::<Map<_, _>>())
}

pub struct EffectMacroTask;
impl MacroTask for EffectMacroTask {
    fn channel(&self) -> &'static str { "effect" }
    fn handle<'a>(&'a self, method: &'a str, data: Value, _variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            log::regular(&format!("trigger effect: {method}"));
            registry::notify("notify_effect", object([
                ("target", data.get("target").cloned()),
                ("effect", Some(json!(method))),
                ("content", Some(first(&data, &["content"]).cloned().unwrap_or(json!("")))),
                ("options", Some(first(&data, &["options"]).cloned().unwrap_or(json!({})))),
            ]));
            Ok(())
        })
    }
}

pub struct AnimationMacroTask;
impl MacroTask for AnimationMacroTask {
    fn channel(&self) -> &'static str { "animation" }
    fn handle<'a>(&'a self, method: &'a str, data: Value, _variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            let mut start = first(&data, &["startFrame", "start_frame"]).cloned().unwrap_or(json!(0));
            let mut stop = first(&data, &["stopFrame", "stop_frame"]).cloned().unwrap_or(Value::Null);
            let reverse = matches!(data.get("reverse"), Some(Value::Bool(true))) || data.get("reverse").and_then(Value::as_str) == Some("true");
            if stop.is_null() { stop = first(&data, &["totalFrames", "total_frames"]).cloned().unwrap_or(Value::Null); }
            if reverse && !stop.is_null() && js::compare(&start, &stop) == Some(std::cmp::Ordering::Less) { std::mem::swap(&mut start, &mut stop); }
            let speed = first(&data, &["speed"]).cloned().unwrap_or(json!(1));
            let looping = first(&data, &["loop"]).cloned().unwrap_or(json!(false));
            log::regular(&format!("trigger animation: {} {} -> {} speed: {} loop: {} {}",
                data.get("target").map_or("undefined".into(), js::to_string), js::to_string(&start), js::to_string(&stop), js::to_string(&speed), js::to_string(&looping),
                data.get("src").map(js::to_string).unwrap_or_default()));
            registry::notify("notify_animation_update", object([
                ("target", data.get("target").cloned()),
                ("src", data.get("src").cloned()),
                ("animation", Some(json!(method))),
                ("startFrame", Some(start)),
                ("stopFrame", Some(stop)),
                ("speed", Some(speed)),
                ("loop", Some(looping)),
                ("totalFrames", first(&data, &["totalFrames", "total_frames"]).cloned()),
                ("frameRate", first(&data, &["frameRate", "frame_rate"]).cloned()),
                ("variables", Some(first(&data, &["variables"]).cloned().unwrap_or(json!({})))),
            ]));
            Ok(())
        })
    }
}

/// Pushes a value to the overlay's variable controllers without storing it as a bot variable.
pub struct OverlayVariableMacroTask;
impl MacroTask for OverlayVariableMacroTask {
    fn channel(&self) -> &'static str { "overlay_variable" }
    fn handle<'a>(&'a self, method: &'a str, data: Value, _variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            if method != "show" { log::warn(&format!("invalid overlay_variable method: {method}")); return Ok(()); }
            let key = data.get("key").filter(|key| !key.is_null()).map(js::to_string).unwrap_or_default().trim().to_owned();
            if key.is_empty() { log::warn("overlay_variable show requires key"); return Ok(()); }
            let value = first(&data, &["value"]).cloned().unwrap_or(Value::Null);
            log::regular(&format!("overlay variable show {key}={value}"));
            registry::notify("notify_overlay_variable", json!({"key": key, "value": value}));
            Ok(())
        })
    }
}

pub fn register() {
    register_task(EffectMacroTask);
    register_task(AnimationMacroTask);
    register_task(OverlayVariableMacroTask);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undefined_properties_are_dropped() {
        assert_eq!(object([("a", Some(json!(1))), ("b", None), ("c", Some(Value::Null))]), json!({"a": 1, "c": null}));
    }

    async fn animation(data: Value) -> Value {
        let mut updates = registry::get().subscribe();
        AnimationMacroTask.handle("play", data, &Variables::default()).await.unwrap();
        loop {
            let update = updates.recv().await.unwrap();
            if update.method == "notify_animation_update" { return update.data; }
        }
    }

    #[tokio::test]
    async fn animation_defaults_and_reverse() {
        let sent = animation(json!({"target": "t", "total_frames": 90, "frame_rate": 30})).await;
        assert_eq!(sent, json!({"target": "t", "animation": "play", "startFrame": 0, "stopFrame": 90, "speed": 1, "loop": false, "totalFrames": 90, "frameRate": 30, "variables": {}}));
        let reversed = animation(json!({"target": "t", "totalFrames": 90, "reverse": "true", "src": "a.json"})).await;
        assert_eq!((reversed["startFrame"].clone(), reversed["stopFrame"].clone(), reversed["src"].clone()), (json!(90), json!(0), json!("a.json")));
    }
}
