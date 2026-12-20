//! The variables the macro editor offers for autocomplete (TS TemplateVariableEditorHelper,
//! `macro/template_variables`): the template tree a macro of this kind would run with, filled with
//! example values, flattened to `${path}` expressions.
//! Deviation: TS skips an object it already visited (same instance); here every path is listed.
use super::{context, js};
use crate::{abstracts::api::{api_error, FnApi}, events, overlay::timer, server::apis::register, twitch::{channel_points, commands::config as commands, users}};
use serde_json::{json, Map, Value};
use std::{cmp::Ordering, collections::BTreeSet};

/// A context the editor can build: `(context, name, payload)`.
struct Context { context: &'static str, name: Option<String>, payload: Map<String, Value> }

fn text(value: Option<&Value>) -> String { value.filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default() }

fn first<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> { keys.iter().find_map(|key| value.get(*key).filter(|v| !v.is_null())) }

fn normalize_context(value: &str) -> &'static str {
    let mut normalized = String::new();
    let mut in_separator = false;
    for c in value.trim().to_lowercase().chars() {
        if c.is_whitespace() || c == '-' { if !in_separator { normalized.push('_'); } in_separator = true; } else { normalized.push(c); in_separator = false; }
    }
    match normalized.as_str() {
        "event" | "events" => "event",
        "command" | "commands" => "command",
        "channel_point" | "channel_points" | "channelpoint" | "reward" => "channel_point",
        "timer" | "timers" => "timer",
        "auto_macro" | "auto_macros" | "automacro" => "auto_macro",
        "macro" | "generic" => "macro",
        _ => "auto",
    }
}

fn uuid(prefix: &str) -> String { format!("{prefix}_editor_{}", uuid::Uuid::new_v4()) }

/// TS `safeJsonValue`: a string that holds JSON is parsed.
fn safe_json_value(value: &Value) -> Value {
    let Some(text) = value.as_str() else { return value.clone() };
    let trimmed = text.trim();
    if !(trimmed.starts_with('{') || trimmed.starts_with('[')) { return value.clone(); }
    serde_json::from_str(trimmed).unwrap_or_else(|_| value.clone())
}

/// TS `getSimulationDummyValue`.
fn dummy_value(field: &Value) -> Value {
    if let Some(default) = field.get("default") { return if field["json"] == json!(true) { safe_json_value(default) } else { default.clone() }; }
    match field["type"].as_str() {
        Some("number") => json!(1),
        Some("boolean") => json!(false),
        Some("select") => field["options"][0].get("value").filter(|v| !v.is_null()).cloned().unwrap_or_else(|| json!("example")),
        _ => json!("example"),
    }
}

fn object(value: Value) -> Map<String, Value> { value.as_object().cloned().unwrap_or_default() }

fn event_context(config_name: &str) -> Option<Context> {
    let entry = events::entry(config_name)?;
    let name = entry["configName"].as_str().unwrap_or_default().to_owned();
    let mut event = if entry["channel"] == "twitch" { object(json!({"broadcasterId": "123456789", "broadcasterName": "testchannel", "broadcasterDisplayName": "TestChannel"})) } else { Map::new() };
    for field in entry["simulationFields"].as_array().into_iter().flatten() { event.insert(text(field.get("name")), dummy_value(field)); }
    // Like runtime events: the properties are available directly and through the event object.
    let mut payload = object(json!({"eventUuid": uuid(&name)}));
    payload.extend(event.clone());
    payload.insert("event".into(), Value::Object(event));
    Some(Context { context: "event", name: Some(name), payload })
}

fn command_param_example(param: &Value) -> Value {
    match param.get("type").filter(|v| !v.is_null()).map_or("string".to_owned(), js::to_string).as_str() {
        "number" => json!(1),
        "user" => users::example_user_object(Map::new()),
        "subcommand" => param["subcommands"][0].get("name").filter(|v| !v.is_null()).cloned().unwrap_or_else(|| json!("example")),
        "all" => json!("example text"),
        _ => json!("example"),
    }
}

fn command_context(name: &str, macro_name: &str) -> Option<Context> {
    let configured = commands::configured_commands();
    let all = configured.as_object()?;
    let found = commands::resolve_command_name(name).filter(|resolved| all.contains_key(resolved)).map(|resolved| (resolved.clone(), all[&resolved].clone()))
        .or_else(|| (!macro_name.is_empty()).then(|| all.iter().find(|(_, config)| text(config.get("macro")).trim() == macro_name).map(|(name, config)| (name.clone(), config.clone()))).flatten())?;
    let params: Map<String, Value> = found.1["params"].as_array().into_iter().flatten().filter(|param| !text(param.get("name")).trim().is_empty())
        .map(|param| (text(param.get("name")), command_param_example(param))).collect();
    let context = json!({"messageId": "editor-message-id", "userId": "987654321", "userName": "testuser", "userDisplayName": "TestUser", "broadcasterId": "123456789", "broadcasterName": "testchannel"});
    let mut payload = object(json!({"eventUuid": uuid("command"), "command": found.0, "params": params}));
    payload.extend(object(context.clone()));
    payload.insert("context".into(), context);
    payload.extend(params);
    Some(Context { context: "command", name: Some(found.0), payload })
}

fn channel_point_context(name: &str, macro_name: &str) -> Option<Context> {
    let points = channel_points::update_payload()["all"].as_array().cloned().unwrap_or_default();
    let wanted = name.trim().to_lowercase();
    let point = points.iter().find(|point| ["name", "label", "twitch_name", "twitch_label", "title"].iter().any(|key| text(point.get(*key)).trim().to_lowercase() == wanted))
        .or_else(|| (!macro_name.is_empty()).then(|| points.iter().find(|point| text(point.get("macro")).trim() == macro_name)).flatten())?;
    let title = first(point, &["twitch_label", "label", "name"]).map_or("Test Reward".to_owned(), js::to_string);
    let input = if point["input_required"] == json!(true) { "Example viewer input" } else { "" };
    let cost = Some(js::to_number(&point.get("cost").filter(|v| !v.is_null()).cloned().unwrap_or(json!(100)))).filter(|cost| *cost != 0.0 && !cost.is_nan()).unwrap_or(100.0);
    let event = json!({
        "id": "editor-redemption-id", "redemptionId": "editor-redemption-id", "broadcasterId": "123456789", "broadcasterName": "testchannel", "broadcasterDisplayName": "TestChannel",
        "userId": "987654321", "userName": "testuser", "userDisplayName": "TestUser",
        "rewardId": point.get("id").filter(|v| !v.is_null()).map_or("editor-reward-id".to_owned(), js::to_string), "rewardTitle": title, "rewardName": title,
        "rewardCost": js::number(cost), "rewardPrompt": text(point.get("prompt")), "input": input, "userInput": input, "status": "unfulfilled",
    });
    let mut payload = object(json!({"eventUuid": uuid("channel_point")}));
    payload.extend(object(event.clone()));
    payload.insert("event".into(), event);
    payload.insert("channelPoint".into(), json!({"title": title, "userId": "987654321", "userName": "testuser", "userDisplayName": "TestUser", "broadcasterName": "testchannel", "input": input}));
    Some(Context { context: "channel_point", name: Some(first(point, &["name", "label"]).map_or(title.clone(), js::to_string)), payload })
}

fn timer_context(name: &str, macro_name: &str) -> Option<Context> {
    let timers = timer::list();
    let found = timers.iter().find(|item| text(item.get("name")) == name).or_else(|| (!macro_name.is_empty()).then(|| timers.iter().find(|item| text(item.get("finished_macro")) == macro_name)).flatten());
    if found.is_none() && name.is_empty() { return None; }
    let timer_name = found.map(|timer| text(timer.get("name"))).unwrap_or_else(|| if name.is_empty() { "timer".to_owned() } else { name.to_owned() });
    let number = |key: &str, fallback: f64| { let value = found.and_then(|timer| timer.get(key)).map_or(fallback, js::to_number); if value == 0.0 || value.is_nan() { fallback } else { value } };
    let total = Some(found.and_then(|timer| timer.get("defaultTime")).or_else(|| found.and_then(|timer| timer.get("time"))).map_or(60.0, js::to_number)).filter(|total| *total != 0.0 && !total.is_nan()).unwrap_or(60.0);
    let remaining = number("time", total);
    let progress = found.and_then(|timer| timer.get("progress")).map_or(0.0, js::to_number);
    let payload = object(json!({"timer": {
        "name": timer_name, "time": js::number(remaining), "defaultTime": js::number(total), "progress": js::number(if progress.is_nan() { 0.0 } else { progress }),
        "end": found.and_then(|timer| timer.get("end")).filter(|v| !v.is_null()).cloned().unwrap_or(json!("blink")),
        "finished_macro": found.and_then(|timer| timer.get("finished_macro")).filter(|v| !v.is_null()).map_or(macro_name.to_owned(), js::to_string),
    }}));
    Some(Context { context: "timer", name: Some(timer_name), payload })
}

fn detect_context(name: &str, macro_name: &str) -> Context {
    event_context(if name.is_empty() { macro_name } else { name })
        .or_else(|| channel_point_context(name, macro_name))
        .or_else(|| command_context(name, macro_name))
        .or_else(|| timer_context(name, macro_name))
        .unwrap_or_else(|| Context { context: "macro", name: Some(if macro_name.is_empty() { name } else { macro_name }.to_owned()).filter(|name| !name.is_empty()), payload: Map::new() })
}

/// One `${path}` of the tree.
fn flatten(value: &Value, prefix: &str, output: &mut Vec<Value>) {
    let kind = |value: &Value| match value { Value::Null => "null", Value::Array(_) => "array", Value::Object(_) => "object", Value::String(_) => "string", Value::Number(_) => "number", Value::Bool(_) => "boolean" };
    let leaf = |output: &mut Vec<Value>, value: &Value| output.push(json!({"path": prefix, "expression": format!("${{{prefix}}}"), "type": kind(value), "example": value}));
    match value {
        Value::Array(list) if !list.is_empty() => for (index, item) in list.iter().enumerate() { flatten(item, &if prefix.is_empty() { index.to_string() } else { format!("{prefix}.{index}") }, output); },
        Value::Object(map) if !map.is_empty() => for (key, item) in map { flatten(item, &if prefix.is_empty() { key.clone() } else { format!("{prefix}.{key}") }, output); },
        _ => if !prefix.is_empty() { leaf(output, value) },
    }
}

/// `localeCompare`: punctuation before digits before letters, case-insensitive first, lowercase before uppercase.
fn locale_compare(a: &str, b: &str) -> Ordering {
    let rank = |c: char| if c.is_alphabetic() { 2 } else if c.is_numeric() { 1 } else { 0 };
    let key = |text: &str| -> Vec<(u8, char)> { text.to_lowercase().chars().map(|c| (rank(c), c)).collect() };
    key(a).cmp(&key(b)).then_with(|| b.cmp(a))
}

/// TS `getEditorTemplateVariables`.
pub fn template_variables(input: &Value) -> Result<Value, String> {
    let requested = normalize_context(&first(input, &["context", "type", "source"]).map_or("auto".to_owned(), js::to_string));
    let name = first(input, &["name", "configName", "source_name"]).map(js::to_string).unwrap_or_default().trim().to_owned();
    let macro_name = first(input, &["macro", "macroName"]).map(js::to_string).unwrap_or_else(|| if requested == "macro" || requested == "auto" { name.clone() } else { String::new() }).trim().to_owned();
    let either = if name.is_empty() { &macro_name } else { &name };
    let context = match requested {
        "event" => event_context(either),
        "command" => command_context(&name, &macro_name),
        "channel_point" => channel_point_context(&name, &macro_name),
        "timer" => timer_context(&name, &macro_name),
        "auto_macro" => Some(Context { context: "auto_macro", name: Some(either.clone()).filter(|name| !name.is_empty()), payload: Map::new() }),
        "macro" => Some(Context { context: "macro", name: Some(if macro_name.is_empty() { name.clone() } else { macro_name.clone() }).filter(|name| !name.is_empty()), payload: Map::new() }),
        _ => Some(detect_context(&name, &macro_name)),
    }.ok_or_else(|| format!("{requested} context not found{}", if name.is_empty() { String::new() } else { format!(": {name}") }))?;

    let mut payload = context.payload;
    if let Some(custom) = input.get("variables").and_then(Value::as_object) { payload.extend(custom.clone()); }
    users::add_example_user_variables(&mut payload);
    // Like running a macro: the global roots first, then the payload on top.
    let mut tree = context::template_variables(&json!({}));
    tree.extend(payload.clone());

    let mut payload_paths = Vec::new();
    flatten(&Value::Object(payload.clone()), "", &mut payload_paths);
    let payload_paths: BTreeSet<String> = payload_paths.iter().filter_map(|entry| entry["path"].as_str().map(str::to_owned)).collect();
    let direct_roots: BTreeSet<&String> = payload.iter().filter(|(_, value)| !value.is_object() && !value.is_array()).map(|(key, _)| key).collect();
    // Direct values first (`${userDisplayName}`), then the structured copies (`${event.userDisplayName}`), then the global roots.
    let priority = |path: &str| {
        let root = path.split('.').next().unwrap_or_default().to_owned();
        if payload_paths.contains(path) && direct_roots.contains(&root) { 0 } else if payload_paths.contains(path) { 1 } else { 2 }
    };
    let mut paths = Vec::new();
    flatten(&Value::Object(tree.clone()), "", &mut paths);
    paths.sort_by(|a, b| {
        let (a, b) = (a["path"].as_str().unwrap_or_default(), b["path"].as_str().unwrap_or_default());
        priority(a).cmp(&priority(b)).then_with(|| locale_compare(a, b))
    });

    let mut result = Map::new();
    result.insert("context".into(), json!(context.context));
    result.insert("requested_context".into(), json!(requested));
    if let Some(name) = context.name.clone().or_else(|| Some(name).filter(|name| !name.is_empty())).filter(|name| !name.is_empty()) { result.insert("name".into(), json!(name)); }
    if !macro_name.is_empty() { result.insert("macro".into(), json!(macro_name)); }
    result.insert("payload".into(), Value::Object(payload));
    result.insert("template_variables".into(), Value::Object(tree));
    result.insert("paths".into(), Value::Array(paths));
    Ok(Value::Object(result))
}

pub fn register_apis() -> Result<(), String> {
    register(FnApi::post("macro/template_variables", "macro_template_variables", |data| async move {
        match template_variables(&data) { Ok(result) => result, Err(error) => api_error(error) }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contexts_are_normalized() {
        assert_eq!((normalize_context("Channel-Point"), normalize_context(" EVENTS "), normalize_context("auto macro"), normalize_context("x"), normalize_context("generic")),
            ("channel_point", "event", "auto_macro", "auto", "macro"));
    }

    #[test]
    fn flattening_lists_leaves_and_empty_containers() {
        let mut paths = Vec::new();
        flatten(&json!({"a": {"b": 1, "c": []}, "d": [{"e": "x"}], "f": {}, "g": null}), "", &mut paths);
        let listed: Vec<(String, String)> = paths.iter().map(|entry| (js::to_string(&entry["path"]), js::to_string(&entry["type"]))).collect();
        assert_eq!(listed, [("a.b", "number"), ("a.c", "array"), ("d.0.e", "string"), ("f", "object"), ("g", "null")].map(|(a, b)| (a.to_owned(), b.to_owned())));
        assert_eq!(paths[0]["expression"], "${a.b}");
    }

    #[test]
    fn dummy_values_follow_the_field() {
        assert_eq!(dummy_value(&json!({"type": "number"})), 1);
        assert_eq!(dummy_value(&json!({"type": "select", "options": [{"value": "x"}]})), "x");
        assert_eq!(dummy_value(&json!({"type": "textarea", "default": "[1]", "json": true})), json!([1]));
        assert_eq!(dummy_value(&json!({"type": "text", "default": "[1]"})), "[1]");
        assert_eq!(dummy_value(&json!({"type": "text"})), "example");
    }

    #[test]
    fn locale_order_puts_punctuation_before_digits_before_letters() {
        let mut list = vec!["b", "a.b", "a_b", "A", "a1", "a"];
        list.sort_by(|a, b| locale_compare(a, b));
        assert_eq!(list, ["a", "A", "a.b", "a_b", "a1", "b"]);
    }

    #[test]
    fn an_event_context_gets_its_fields_directly_and_in_event() {
        let result = template_variables(&json!({"context": "event", "name": "event_obs_connected"})).unwrap();
        assert_eq!(result["context"], "event");
        assert_eq!(result["payload"]["connectionName"], "default");
        assert_eq!(result["payload"]["event"]["connected"], true);
        assert!(result["paths"].as_array().unwrap().iter().any(|entry| entry["path"] == "connectionName"));
        assert_eq!(template_variables(&json!({"context": "event", "name": "nope"})).unwrap_err(), "event context not found: nope");
        let user = template_variables(&json!({"context": "macro", "variables": {"userId": "5", "userName": "bob"}})).unwrap();
        assert_eq!(user["payload"]["user"]["name"], "bob");
    }
}
