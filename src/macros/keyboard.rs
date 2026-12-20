//! The `keyboard` macro channel (TS KeyboardMacroTask): `press` normalizes the keys and tells the
//! keyboard firmware (a WebSocket client) with `trigger_keyboard`.
use crate::{abstracts::macro_task::{MacroTask, TaskFuture, Variables}, internal::log, macros::js, server::registry};
use serde_json::{json, Value};

const MIN_DURATION_MS: f64 = 10.0;

const ALIASES: &[(&str, &str)] = &[
    ("ctrl", "ctrl_left"), ("control", "ctrl_left"), ("ctrlleft", "ctrl_left"), ("leftctrl", "ctrl_left"), ("ctrl_left", "ctrl_left"),
    ("ctrlright", "ctrl_right"), ("rightctrl", "ctrl_right"), ("ctrl_right", "ctrl_right"),
    ("alt", "alt_left"), ("altleft", "alt_left"), ("leftalt", "alt_left"), ("alt_left", "alt_left"),
    ("altright", "alt_right"), ("rightalt", "alt_right"), ("altgr", "alt_right"), ("alt_right", "alt_right"),
    ("escape", "esc"), ("esc", "esc"), ("tab", "tab"), ("insert", "insert"), ("ins", "insert"), ("delete", "delete"), ("del", "delete"),
    ("home", "home"), ("end", "end"), ("backspace", "backspace"), ("space", "space"), ("spacebar", "space"),
];

/// TS `extractKeys`: arrays are flattened, objects give their truthy keys, text is split at `,` `+` and newlines.
fn extract_keys(value: &Value) -> Vec<String> {
    match value {
        Value::Array(entries) => entries.iter().flat_map(extract_keys).collect(),
        Value::Null => Vec::new(),
        Value::Object(entries) => entries.iter().filter(|(_, enabled)| js::truthy(enabled)).map(|(key, _)| key.clone()).collect(),
        other => {
            let raw = js::to_string(other).trim().to_owned();
            if raw.is_empty() { return Vec::new(); }
            if raw.starts_with('[') && raw.ends_with(']') {
                if let Ok(Value::Array(parsed)) = serde_json::from_str::<Value>(&raw) { return parsed.iter().map(js::to_string).collect(); }
            }
            let inner = raw.strip_prefix('[').unwrap_or(&raw);
            let inner = inner.strip_suffix(']').unwrap_or(inner);
            inner.split([',', '+', '\n']).map(|key| {
                let key = key.trim();
                let key = key.strip_prefix(['\'', '"']).unwrap_or(key);
                key.strip_suffix(['\'', '"']).unwrap_or(key).to_owned()
            }).filter(|key| !key.is_empty()).collect()
        }
    }
}

/// TS `normalizeKey`: one character is the key itself, longer names go through the aliases.
fn normalize_key(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() { return None; }
    if raw.encode_utf16().count() == 1 { return Some(raw.to_lowercase()); }
    let mut lookup = String::new();
    let mut in_gap = false;
    for ch in raw.to_lowercase().chars() {
        if ch.is_whitespace() || ch == '-' { if !in_gap { lookup.push('_'); } in_gap = true; } else { lookup.push(ch); in_gap = false; }
    }
    let find = |name: &str| ALIASES.iter().find(|(alias, _)| *alias == name).map(|(_, key)| (*key).to_owned());
    find(&lookup).or_else(|| find(&lookup.replace('_', "")))
}

fn normalize_keys(value: &Value) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for raw in extract_keys(value) {
        match normalize_key(&raw) {
            Some(key) => { if !keys.contains(&key) { keys.push(key); } }
            None => log::warn(&format!("unsupported keyboard key ignored: {raw}")),
        }
    }
    keys
}

/// TS `normalizeDuration`: at least 10 ms, rounded.
fn normalize_duration(value: &Value) -> f64 {
    let duration = js::to_number(value);
    if !duration.is_finite() { return MIN_DURATION_MS; }
    MIN_DURATION_MS.max((duration + 0.5).floor())
}

struct KeyboardMacroTask;

impl MacroTask for KeyboardMacroTask {
    fn channel(&self) -> &'static str { "keyboard" }
    fn handle<'a>(&'a self, method: &'a str, data: Value, _variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            log::regular(&format!("trigger keyboard: {method}"));
            if method != "press" { log::warn(&format!("invalid keyboard method: {method}")); return Ok(()); }
            let given = |key: &str| data.get(key).filter(|value| !value.is_null());
            let keys = normalize_keys(given("keys").or_else(|| given("key")).unwrap_or(&Value::Null));
            if keys.is_empty() { log::warn("keyboard press task has no keys supported by the connected firmware"); return Ok(()); }
            let name = given("name").map_or_else(|| "macro".to_owned(), js::to_string);
            let duration_value = given("duration").filter(|value| value.as_str() != Some(""));
            // The firmware expects the field; 0 makes it use its default duration.
            let duration = duration_value.map_or(0.0, normalize_duration);
            let shown = if duration_value.is_some() { format!("{}ms", js::to_string(&js::number(duration))) } else { "firmware-default".to_owned() };
            log::regular(&format!("send keyboard press: name={name}, keys=[{}], duration={shown}", keys.join(", ")));
            registry::notify("trigger_keyboard", json!({"name": name, "keys": keys, "duration": js::number(duration)}));
            Ok(())
        })
    }
}

pub fn register_task() { super::register_task(KeyboardMacroTask); }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_come_from_text_lists_and_objects() {
        assert_eq!(normalize_keys(&json!("Ctrl + A, 'b', \"Space Bar\"")), ["ctrl_left", "a", "b", "space"]);
        assert_eq!(normalize_keys(&json!("[ctrl_left, a]")), ["ctrl_left", "a"]);
        assert_eq!(normalize_keys(&json!("[\"Alt-Gr\", \"del\"]")), ["alt_right", "delete"]);
        assert_eq!(normalize_keys(&json!(["a", ["A", "b"], {"c": true, "d": 0}])), ["a", "b", "c"]);
        assert_eq!(normalize_keys(&json!("F13, esc")), ["esc"], "unknown keys are dropped");
        assert_eq!(normalize_keys(&json!(5)), ["5"]);
        assert!(normalize_keys(&Value::Null).is_empty() && normalize_keys(&json!("  ")).is_empty());
    }

    #[test]
    fn durations_have_a_floor_and_zero_means_default() {
        assert_eq!((normalize_duration(&json!(3)), normalize_duration(&json!("250.5")), normalize_duration(&json!("x"))), (10.0, 251.0, 10.0));
    }

    #[tokio::test]
    async fn a_press_is_sent_to_the_firmware() {
        let mut updates = registry::get().subscribe();
        let run = |data: Value| async move { KeyboardMacroTask.handle("press", data, &Variables::default()).await.unwrap() };
        run(json!({"keys": "ctrl+c", "duration": 5})).await;
        run(json!({"key": "a", "name": "x"})).await;
        run(json!({"keys": "nonsense"})).await;
        let mut sent = Vec::new();
        while let Ok(update) = updates.try_recv() { if update.method == "trigger_keyboard" { sent.push(update.data); } }
        assert_eq!(sent, [json!({"name": "macro", "keys": ["ctrl_left", "c"], "duration": 10}), json!({"name": "x", "keys": ["a"], "duration": 0})]);
    }
}
