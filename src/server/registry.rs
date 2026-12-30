//! Thread-safe notification registry. Updates can originate on any Tokio runtime / OS thread.
use serde_json::{Value, json};
use std::{collections::{BTreeSet, HashMap}, sync::{Mutex, OnceLock}};
use tokio::sync::broadcast;

/// Methods that carry full state: kept as a snapshot, diffed per connection and
/// replayed on registration. Copied from the TS `statefulEndpoints`, plus the
/// Rust-only `notify_twitch_connection`. Every other method is a one-shot event.
pub const STATEFUL: &[&str] = &[
    "notify_interaction_queue",
    "notify_assets_update",
    "notify_ads",
    "notify_toggle_element",
    "notify_source_update",
    "notify_system_info",
    "notify_audio_update",
    "notify_virtual_audio_cables",
    "notify_channel_point_update",
    "notify_shield_mode",
    "notify_game_update",
    "notify_timer",
    "notify_visible_element",
    "notify_connection",
    "notify_connection_names",
    "notify_connection_update",
    "notify_config_update",
    "notify_obs_scene_update",
    "notify_obs_scene_update_named",
    "notify_obs_audio_update",
    "notify_obs_audio_update_named",
    "notify_test_mode",
    "notify_voice_list_update",
    "notify_macro_update",
    "notify_commands_update",
    "notify_auto_macros_update",
    "notify_rotating_scene_update",
    "notify_rotating_scene_runtime_update",
    "notify_dashboard_cards_update",
    "notify_variables_update",
    "notify_giveaway_update",
    "notify_yolobox_update",
    "notify_music_show",
    "notify_music_update",
    "notify_audio_outputs_update",
    "notify_audio_presets_update",
    "notify_storage_update",
    "notify_integrations_update",
    "notify_settings_update",
    "notify_playlist_update",
    "notify_song_request_update",
    "notify_reload_update",
    "notify_update_manager",
    "notify_ollama_update",
    "notify_webcam_update",
    "notify_microphones_update",
    "notify_events_update",
    "notify_dynamic_data_update",
    "notify_speedtest_update",
    "notify_category_library_update",
    "notify_category_active",
    "notify_category_style_update",
    "notify_twitch_data",
    "notify_twitch_user_list",
    "notify_currencies_update",
    "notify_twitch_connection",
    "notify_startup_update",
    "notify_cloud_moderators",
    "notify_bot2bot_update",
    "notify_mcp_activity",
];

/// TS `validEndpoints`: what `register_endpoints ["all"]` expands to (together with
/// every other method that was published).
pub const KNOWN: &[&str] = &[
    "notify_alert",
    "notify_alert_query",
    "notify_interaction",
    "notify_interaction_queue",
    "notify_interaction_log_update",
    "notify_assets_update",
    "notify_ads",
    "notify_effect",
    "notify_toggle_element",
    "notify_random_clips",
    "notify_source_update",
    "notify_system_info",
    "notify_audio_update",
    "notify_virtual_audio_cables",
    "notify_channel_point_update",
    "notify_shield_mode",
    "notify_game_update",
    "notify_throttle",
    "notify_timer",
    "notify_visible_element",
    "notify_connection",
    "notify_connection_names",
    "notify_connection_update",
    "notify_config_update",
    "notify_obs_scene_update",
    "notify_obs_scene_update_named",
    "notify_obs_audio_update",
    "notify_obs_audio_update_named",
    "notify_test_mode",
    "notify_power_button",
    "notify_voice_list_update",
    "notify_macro_update",
    "notify_commands_update",
    "notify_auto_macros_update",
    "notify_rotating_scene_update",
    "notify_rotating_scene_runtime_update",
    "notify_dashboard_cards_update",
    "notify_variables_update",
    "notify_giveaway_update",
    "notify_yolobox_update",
    "notify_music_show",
    "notify_music_update",
    "notify_animation_update",
    "notify_css_update",
    "trigger_keyboard",
    "notify_overlay_variable",
    "notify_audio_outputs_update",
    "notify_audio_presets_update",
    "notify_media_update",
    "notify_storage_update",
    "notify_variables_update",
    "notify_integrations_update",
    "notify_settings_update",
    "notify_playlist_update",
    "notify_song_request_update",
    "notify_reload_update",
    "notify_service_reload",
    "notify_update_manager",
    "notify_ollama_update",
    "notify_webcam_update",
    "notify_microphones_update",
    "notify_events_update",
    "notify_dynamic_data_update",
    "notify_speedtest_update",
    "notify_restore_ready",
    "notify_restore_complete",
    "notify_restore_cancelled",
    "notify_category_library_update",
    "notify_category_active",
    "notify_category_style_update",
    "notify_twitch_data",
    "notify_twitch_user_list",
    "notify_currencies_update",
    "notify_users_changed",
    "notify_startup_update",
    "notify_cloud_moderators",
    "notify_bot2bot_update",
    "notify_mcp_activity",
];

#[derive(Clone, Debug)]
pub struct Update {
    pub method: String,
    pub data: Value,
    /// One-shot event: delivered as sent, never diffed and not kept as a snapshot.
    pub event: bool,
}

pub struct Registry {
    tx: broadcast::Sender<Update>,
    snapshots: Mutex<HashMap<String, Value>>,
    events: Mutex<BTreeSet<String>>,
}

static GLOBAL: OnceLock<Registry> = OnceLock::new();
pub fn get() -> &'static Registry {
    GLOBAL.get_or_init(|| {
        let (tx, _) = broadcast::channel(256);
        Registry {tx, snapshots: Mutex::new(HashMap::new()), events: Mutex::new(BTreeSet::new())}
    })
}

impl Registry {
    pub fn subscribe(&self) -> broadcast::Receiver<Update> { self.tx.subscribe() }
    /// Publishes `method`. Stateful methods keep a snapshot and are sent as deltas;
    /// anything else is a one-shot event (TS non-stateful `websocket.send`): subscribers
    /// get exactly this payload every time and new subscribers do not get it replayed.
    pub fn notify(&self, method: &str, data: Value) {
        let event = !is_stateful(method);
        let update = Update { method: method.to_owned(), data, event };
        if event {
            self.events.lock().unwrap().insert(method.to_owned());
            let _ = self.tx.send(update);
        } else {
            // Publish while holding the snapshot lock so two worker threads
            // cannot broadcast concurrent updates in the opposite order.
            let mut snapshots = self.snapshots.lock().unwrap();
            snapshots.insert(state_key(method, &update.data), update.data.clone());
            let _ = self.tx.send(update);
        }
    }
    pub fn snapshot(&self, method: &str) -> Option<Value> {
        self.snapshots.lock().unwrap().get(method).cloned()
    }
    /// Every state of `method`: one, except for the named OBS notifies that have one per connection.
    pub fn snapshots_of(&self, method: &str) -> Vec<Value> {
        let snapshots = self.snapshots.lock().unwrap();
        let mut states: Vec<(&String, &Value)> = snapshots.iter()
            .filter(|(key, _)| key.as_str() == method || key.strip_prefix(method).is_some_and(|rest| rest.starts_with(':')))
            .collect();
        states.sort_by(|a, b| a.0.cmp(b.0));
        states.into_iter().map(|(_, value)| value.clone()).collect()
    }
    pub fn list(&self) -> Vec<String> {
        let mut keys: Vec<String> = KNOWN.iter().map(|method| (*method).to_owned()).collect();
        keys.extend(self.snapshots.lock().unwrap().keys().map(|key| key.split(':').next().unwrap_or(key).to_owned()));
        keys.extend(self.events.lock().unwrap().iter().cloned());
        keys.sort(); keys.dedup(); keys
    }
}

pub fn notify(method: &str, data: Value) { get().notify(method, data); }

/// Messages a freshly registered client gets for a one-shot method (TS `initialSend` of values
/// that are not kept as state, e.g. the category media).
pub type Replay = fn() -> Vec<Value>;
static REPLAYS: Mutex<Vec<(&'static str, Replay)>> = Mutex::new(Vec::new());

pub fn register_replay(method: &'static str, replay: Replay) { REPLAYS.lock().unwrap_or_else(|e| e.into_inner()).push((method, replay)); }

pub fn replays_of(method: &str) -> Vec<Value> {
    let replays: Vec<Replay> = REPLAYS.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|(name, _)| *name == method).map(|(_, replay)| *replay).collect();
    replays.into_iter().flat_map(|replay| replay()).collect()
}

/// Key of the state a notification updates (TS `getStateCacheKey`): the named OBS notifies carry
/// independent states per connection, element visibility one per element, everything else one per method.
pub fn state_key(method: &str, data: &Value) -> String {
    match method {
        "notify_obs_scene_update_named" | "notify_obs_audio_update_named" =>
            format!("{method}:{}", data.get("connection").map_or_else(|| "default".to_owned(), crate::macros::js::to_string)),
        _ if is_per_target(method) => format!("{method}:{}", data.get("target").map_or_else(String::new, crate::macros::js::to_string)),
        _ => method.to_owned(),
    }
}

/// Visibility of single overlay elements. Always sent in full: an overlay may have missed the
/// element's earlier state, and it flips an element whose message has no action.
pub fn is_per_target(method: &str) -> bool { matches!(method, "notify_toggle_element" | "notify_visible_element") }

pub fn is_stateful(method: &str) -> bool { STATEFUL.contains(&method) }

/// JSON Merge Patch-style delta; arrays are atomic, and deleted fields become null.
/// `None` indicates no change. Every receiver keeps its own last-sent baseline.
pub fn delta(previous: &Value, next: &Value) -> Option<Value> {
    if previous == next { return None; }
    match (previous, next) {
        (Value::Object(a), Value::Object(b)) => {
            let mut changes = serde_json::Map::new();
            for (key, value) in b {
                match a.get(key) {
                    Some(prev) => { if let Some(change) = delta(prev, value) { changes.insert(key.clone(), change); } }
                    None => { changes.insert(key.clone(), value.clone()); }
                }
            }
            for key in a.keys() { if !b.contains_key(key) { changes.insert(key.clone(), Value::Null); } }
            if changes.is_empty() { None } else { Some(Value::Object(changes)) }
        }
        _ => Some(next.clone()),
    }
}

pub fn notification(method: &str, data: Value, partial: bool) -> Value {
    let mut value = json!({"jsonrpc":"2.0", "method":method, "params":data});
    if partial { value["partial"] = Value::Bool(true); }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn delta_removes_keys() {
        assert_eq!(delta(&json!({"a":1,"b":2}), &json!({"a":1})), Some(json!({"b":null})));
    }
    #[test] fn events_are_not_snapshotted_or_deduplicated() {
        let registry = get();
        let mut updates = registry.subscribe();
        registry.notify("notify_effect", json!({"a": 1}));
        registry.notify("notify_effect", json!({"a": 1}));
        assert!(registry.snapshot("notify_effect").is_none());
        // The registry is global and other tests publish too: only look at our method.
        let mut seen = 0;
        while let Ok(update) = updates.try_recv() {
            if update.method == "notify_effect" { assert!(update.event); seen += 1; }
        }
        assert_eq!(seen, 2, "identical events must both be delivered");
        assert!(registry.list().contains(&"notify_effect".to_owned()));
    }
    #[test] fn state_methods_keep_a_snapshot() {
        let registry = get();
        registry.notify("notify_music_update", json!([1]));
        assert_eq!(registry.snapshot("notify_music_update"), Some(json!([1])));
        assert!(is_stateful("notify_twitch_connection") && !is_stateful("notify_interaction"));
    }
    #[test] fn named_obs_states_are_kept_per_connection() {
        let registry = get();
        registry.notify("notify_obs_scene_update_named", json!({"connection": "main", "scenes": [1]}));
        registry.notify("notify_obs_scene_update_named", json!({"connection": "second", "scenes": [2]}));
        registry.notify("notify_obs_scene_update_named", json!({"connection": "main", "scenes": [3]}));
        // The registry is global: other tests publish their own connections (obs), only ours are compared.
        let ours: Vec<Value> = registry.snapshots_of("notify_obs_scene_update_named").into_iter().filter(|snapshot| ["main", "second"].contains(&snapshot["connection"].as_str().unwrap_or_default())).collect();
        assert_eq!(ours, [json!({"connection": "main", "scenes": [3]}), json!({"connection": "second", "scenes": [2]})]);
        assert!(registry.list().contains(&"notify_obs_scene_update_named".to_owned()));
        assert_eq!(state_key("notify_obs_scene_update_named", &json!({})), "notify_obs_scene_update_named:default");
        assert_eq!(state_key("notify_obs_scene_update", &json!({"connection": "x"})), "notify_obs_scene_update");
    }
    #[test] fn element_visibility_is_kept_per_target() {
        let registry = get();
        for target in ["state-a", "state-b"] { registry.notify("notify_toggle_element", json!({"target": target, "action": "disable"})); }
        // The registry is global: only our targets are compared.
        let ours = registry.snapshots_of("notify_toggle_element").into_iter().filter(|state| state["target"].as_str().is_some_and(|target| target.starts_with("state-"))).count();
        assert_eq!(ours, 2, "a new overlay gets the state of every element");
    }
    #[test] fn notification_has_no_id() {
        assert!(notification("notify_test", json!({}), false).get("id").is_none());
    }
}
