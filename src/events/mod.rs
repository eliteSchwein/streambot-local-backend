//! The event index (TS EventHelper, `api/Events/*`): every event a macro or asset can be bound to,
//! with the fields the panel offers when simulating it, and whether a macro or an asset is
//! configured. The static events and the simulation fields of the Twitch events are data copied
//! from the TS sources (`entries.json`); the Twitch events register themselves when they connect.
//! The `planName` options stay the static ones: TS `refreshSubscriptionPlanNames` has no caller, so they never changed there either.
use crate::{abstracts::api::{api_error, FnApi}, internal::{log, runtime}, macros::{self, js}, overlay::assets, server::{apis::register, registry}, twitch::events::{normalize_config_name, trigger_configured_event}};
use serde_json::{json, Map, Value};
use std::sync::{LazyLock, Mutex, MutexGuard};

/// `{static: [{configName, simulationFields}], twitch: [{configName, monetization, simulationFields}]}`.
static ENTRIES: LazyLock<Value> = LazyLock::new(|| serde_json::from_str(include_str!("entries.json")).expect("entries.json"));

#[derive(Default)]
struct State {
    /// Channel (`twitch`, `obs`, ...) -> entries, in the order of registration like the TS object.
    channels: Vec<(String, Vec<Value>)>,
    /// What the panel got last (`getConfiguredEventIndex`); empty until built.
    index: Map<String, Value>,
    update_scheduled: bool,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| {
    let mut state = State::default();
    for entry in ENTRIES["static"].as_array().into_iter().flatten() { upsert(&mut state, create_entry(entry["configName"].as_str().unwrap_or_default(), entry["simulationFields"].clone())); }
    Mutex::new(state)
});

fn state() -> MutexGuard<'static, State> { STATE.lock().unwrap_or_else(|e| e.into_inner()) }

/// TS `createEventEntry`: `event_obs_scene_changed` -> channel `obs`, name `scene_changed`.
fn create_entry(config_name: &str, simulation_fields: Value) -> Value {
    let normalized = normalize_config_name(config_name);
    let mut parts: Vec<&str> = normalized.split('_').filter(|part| !part.is_empty()).collect();
    if parts.first() == Some(&"event") { parts.remove(0); }
    let channel = if parts.is_empty() { "system".to_owned() } else { parts.remove(0).to_owned() };
    let name = if parts.is_empty() { channel.clone() } else { parts.join("_") };
    json!({
        "name": name, "channel": channel, "configName": normalized,
        "localeKey": format!("events.items.{normalized}"), "channelLocaleKey": format!("events.channels.{channel}"),
        "macro": false, "asset": false, "configured": false,
        "bypass_interaction_queue": false, "strip_emotes": false, "strip_urls": false,
        "simulationFields": simulation_fields,
    })
}

fn upsert(state: &mut State, entry: Value) {
    let channel = entry["channel"].as_str().unwrap_or("system").to_owned();
    let position = match state.channels.iter().position(|(name, _)| *name == channel) {
        Some(position) => position,
        None => { state.channels.push((channel, Vec::new())); state.channels.len() - 1 }
    };
    let entries = &mut state.channels[position].1;
    match entries.iter_mut().find(|item| item["configName"] == entry["configName"]) {
        Some(existing) => if let (Some(existing), Some(entry)) = (existing.as_object_mut(), entry.as_object()) { for (key, value) in entry { existing.insert(key.clone(), value.clone()); } },
        None => entries.push(entry),
    }
}

/// TS `registerEventEntry`: the index is rebuilt once after a burst of registrations.
pub fn register_entry(config_name: &str, simulation_fields: Value) {
    let mut state = state();
    upsert(&mut state, create_entry(config_name, simulation_fields));
    if !std::mem::replace(&mut state.update_scheduled, true) {
        drop(state);
        runtime::spawn(async { tokio::task::yield_now().await; self::state().update_scheduled = false; update_configured_index().await; });
    }
}

/// The Twitch events register when the connection is made (TS `BaseEvent.register`);
/// the ones that need monetization only for affiliates and partners.
pub fn register_twitch_entries(monetized: bool) {
    if !monetized {
        let mut state = state();
        for (_, entries) in &mut state.channels {
            entries.retain(|entry| !ENTRIES["twitch"].as_array().into_iter().flatten().any(|source|
                source["monetization"] == json!(true) && source["configName"] == entry["configName"]));
        }
    }
    for entry in ENTRIES["twitch"].as_array().into_iter().flatten() {
        if entry["monetization"] == json!(true) && !monetized { continue; }
        register_entry(entry["configName"].as_str().unwrap_or_default(), entry["simulationFields"].clone());
    }
}

/// TS `getEventEntries`: `{channel: [entry]}`.
fn entries() -> Value { Value::Object(state().channels.iter().map(|(channel, list)| (channel.clone(), Value::Array(list.clone()))).collect()) }

/// TS `getEventEntry`.
pub fn entry(config_name: &str) -> Option<Value> {
    let name = normalize_config_name(config_name);
    state().channels.iter().flat_map(|(_, list)| list.iter()).find(|item| item["configName"] == json!(name)).cloned()
}

/// The config names of all events, also of the Twitch events that are not registered here.
pub fn known_names() -> Vec<String> {
    let mut names: Vec<String> = ENTRIES["twitch"].as_array().into_iter().flatten().cloned().chain(state().channels.iter().flat_map(|(_, list)| list.iter().cloned()))
        .filter_map(|entry| entry["configName"].as_str().map(str::to_owned)).collect();
    names.sort();
    names.dedup();
    names
}

/// TS `notifyEventsUpdate`.
fn notify_update(index: &Map<String, Value>) { registry::notify("notify_events_update", json!({"events": index})); }

/// The Twitch events that are not registered, since Twitch is not connected or the channel is not monetized.
pub fn unregistered_twitch_entries() -> Vec<Value> {
    ENTRIES["twitch"].as_array().into_iter().flatten().filter_map(|source| {
        let name = source["configName"].as_str()?;
        if entry(name).is_some() { return None; }
        let mut entry = create_entry(name, source["simulationFields"].clone());
        entry["registered"] = json!(false);
        Some(entry)
    }).collect()
}

/// The entry with what its macro and asset say.
pub async fn with_configuration(mut entry: Value) -> Value {
    let name = normalize_config_name(entry["configName"].as_str().unwrap_or_default());
    let macro_config = macros::store::get_or_load(&name).await;
    let macro_has_tasks = macro_config.as_ref().and_then(|config| config["tasks"].as_array()).is_some_and(|tasks| !tasks.is_empty());
    let asset_has_content = assets::has_content(&name).await;
    let asset_config = assets::get(&name).await;
    entry["macro"] = json!(macro_has_tasks);
    entry["asset"] = json!(asset_has_content);
    entry["configured"] = json!(macro_has_tasks || asset_has_content);
    for key in ["bypass_interaction_queue", "strip_emotes", "strip_urls"] { entry[key] = json!(crate::twitch::events::event_option(macro_config.as_ref(), asset_config.as_ref(), key)); }
    entry
}

/// TS `updateConfiguredEventIndex`: which events have a macro or an asset, and their queue and text options.
pub async fn update_configured_index() -> Map<String, Value> {
    let channels = state().channels.clone();
    let mut index = Map::new();
    for (channel, list) in channels {
        let mut next = Vec::new();
        for entry in list {
            next.push(with_configuration(entry).await);
        }
        index.insert(channel, Value::Array(next));
    }
    state().index = index.clone();
    notify_update(&index);
    index
}

/// TS `getConfiguredEventIndex`.
#[allow(dead_code)]
pub async fn configured_index() -> Map<String, Value> {
    let current = state().index.clone();
    if current.is_empty() { update_configured_index().await } else { current }
}

/// The rebuild in the background (TS calls `updateConfiguredEventIndex()` without awaiting).
pub fn spawn_update() { runtime::spawn(async { update_configured_index().await; }); }

/// TS `applySimulationSchema`: the panel's values over the defaults, typed per field.
fn apply_schema(entry: &Value, input: &Value) -> Result<Map<String, Value>, String> {
    let mut output = Map::new();
    for field in entry["simulationFields"].as_array().into_iter().flatten() {
        let name = field["name"].as_str().unwrap_or_default();
        let mut value = input.get(name).filter(|value| !value.is_null() && value.as_str() != Some("")).cloned();
        if value.is_none() { value = field.get("default").cloned(); }
        let missing = value.as_ref().is_none_or(|value| value.is_null() || value.as_str() == Some(""));
        if js::truthy(&field["required"]) && missing { return Err(format!("simulation field '{name}' is required")); }
        let Some(value) = value else { continue };
        let value = match field["type"].as_str() {
            Some("number") => {
                let mut number = js::to_number(&value);
                if !number.is_finite() { return Err(format!("simulation field '{name}' must be a number")); }
                if let Some(min) = field["min"].as_f64() && number < min { number = min; }
                if let Some(max) = field["max"].as_f64() && number > max { number = max; }
                js::number(number)
            }
            Some("boolean") => json!(matches!(&value, Value::Bool(true)) || value.as_str().is_some_and(|text| text == "true" || text == "1") || value.as_f64() == Some(1.0)),
            _ => json!(js::to_string(&value)),
        };
        output.insert(name.to_owned(), value);
    }
    Ok(output)
}

/// TS `simulateConfiguredEvent`: runs the event's macro and asset with the given fields.
pub async fn simulate(config_name: &str, input: &Value) -> Result<Value, String> {
    let entry = entry(config_name).ok_or("event not found")?;
    let name = entry["configName"].as_str().unwrap_or_default().to_owned();
    if !js::truthy(&entry["configured"]) {
        let has_macro = macros::store::get_or_load(&name).await.as_ref().and_then(|config| config["tasks"].as_array()).is_some_and(|tasks| !tasks.is_empty());
        if !has_macro && !assets::has_content(&name).await { return Err("event has no configured macro or asset".into()); }
    }
    let event = apply_schema(&entry, input)?;
    let event_uuid = format!("{name}_simulation_{}", uuid::Uuid::new_v4());
    // Like live Twitch events: the fields are available directly and through the event object.
    let mut variables = event.clone();
    variables.insert("event".into(), Value::Object(event.clone()));
    variables.insert("eventUuid".into(), json!(event_uuid));
    variables.insert("simulation".into(), json!(true));
    trigger_configured_event(&name, variables, None).await;
    Ok(json!({"eventUuid": event_uuid, "event": event}))
}

pub fn register_apis() -> Result<(), String> {
    register(FnApi::post("events/list", "events_list", |_| async move {
        let configured = update_configured_index().await;
        json!({"events": entries(), "configured_events": configured})
    }))?;
    register(FnApi::post("events/simulate", "events_simulate", |params| async move {
        let name = ["configName", "name"].iter().find_map(|key| params.get(*key).filter(|v| !v.is_null())).map(js::to_string).unwrap_or_default().trim().to_owned();
        if name.is_empty() { return api_error("configName is required"); }
        let input = ["event", "variables"].iter().find_map(|key| params.get(*key).filter(|v| !v.is_null())).cloned().unwrap_or_else(|| json!({}));
        match simulate(&name, &input).await {
            Ok(result) => { let mut response = json!({"success": true}); if let (Some(response), Some(result)) = (response.as_object_mut(), result.as_object()) { response.extend(result.clone()); } response }
            Err(error) => { log::debug(&format!("event simulation failed: {error}")); api_error(error) }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_are_named_by_their_config() {
        let entry = create_entry("event_obs_scene_changed", json!([]));
        assert_eq!((entry["channel"].clone(), entry["name"].clone(), entry["localeKey"].clone()), (json!("obs"), json!("scene_changed"), json!("events.items.event_obs_scene_changed")));
        let system = create_entry("event_system_poweron", json!([]));
        assert_eq!((system["channel"].clone(), system["name"].clone()), (json!("system"), json!("poweron")));
        assert_eq!(create_entry("event_kofi", json!([]))["name"], "kofi");
        assert_eq!(create_entry("weird name!", json!([]))["configName"], "weird_name");
    }

    #[test]
    fn static_entries_are_loaded_in_channel_order() {
        let channels: Vec<String> = state().channels.iter().map(|(channel, _)| channel.clone()).collect();
        assert_eq!(&channels[..4], ["system", "music", "kofi", "giveaway"]);
        assert!(entry("event_obs_connected").is_some() && entry("event_twitch_follow").is_none());
        assert_eq!(ENTRIES["twitch"].as_array().unwrap().len(), 44);
    }

    #[test]
    fn simulation_values_follow_the_schema() {
        let follow = create_entry("event_twitch_follow", ENTRIES["twitch"][4]["simulationFields"].clone());
        let event = apply_schema(&follow, &json!({"userDisplayName": "Me", "userId": ""})).unwrap();
        assert_eq!((event["userId"].clone(), event["userDisplayName"].clone()), (json!("987654321"), json!("Me")));
        let cheer = create_entry("event_twitch_cheer", json!([
            {"name": "bits", "type": "number", "default": 100, "min": 1, "required": true},
            {"name": "isAnonymous", "type": "boolean", "default": false},
            {"name": "text", "type": "text"},
        ]));
        let values = apply_schema(&cheer, &json!({"bits": "0", "isAnonymous": "true", "text": 5})).unwrap();
        assert_eq!((values["bits"].clone(), values["isAnonymous"].clone(), values["text"].clone()), (json!(1), json!(true), json!("5")));
        assert!(apply_schema(&cheer, &json!({"bits": "x"})).unwrap_err().contains("must be a number"));
        let required = create_entry("event_x_y", json!([{"name": "a", "type": "text", "required": true}]));
        assert_eq!(apply_schema(&required, &json!({})).unwrap_err(), "simulation field 'a' is required");
    }
}
