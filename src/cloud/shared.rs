//! Pure helpers of the cloud integration (TS CloudShared): method names, parameters, deltas.
use crate::macros::js;
use serde_json::{Map, Value};

/// The first non-blank string among `values`, trimmed.
pub fn first_string<'a>(values: impl IntoIterator<Item = Option<&'a Value>>) -> String {
    values.into_iter().flatten().filter_map(Value::as_str).map(str::trim).find(|text| !text.is_empty()).unwrap_or_default().to_owned()
}

const ALIASES: &[(&str, &str)] = &[
    ("music.play", "music_play"), ("music.pause", "music_pause"), ("music.toggle", "music_toggle_pause"), ("music.toggle_pause", "music_toggle_pause"),
    ("music.next", "music_next"), ("music.prev", "music_back"), ("music.previous", "music_back"), ("music.back", "music_back"),
    ("music.volume", "music_volume"), ("music.volume_relative", "music_volume_relative"), ("music.shuffle", "music_shuffle"), ("music.loop", "music_loop"),
    ("music.songrequest_toggle", "music_songrequest_toggle"), ("music.play_song", "music_play_song"), ("music.status", "music_status"),
    ("music.song_requests.list", "music_song_requests"), ("music.song_requests.remove", "music_song_request_remove"), ("music.song_request.remove", "music_song_request_remove"),
    ("giveaway.start", "start_giveaway"), ("giveaway.stop", "stop_giveaway"), ("giveaway.remove_user", "remove_giveaway_user"),
    ("interaction.remove", "remove_interaction"), ("interactions.remove", "remove_interaction"), ("interaction.trigger", "trigger_interaction"), ("interactions.trigger", "trigger_interaction"),
    ("auto_macro.toggle", "toggle_auto_macro"), ("auto_macros.toggle", "toggle_auto_macro"), ("macro.run", "trigger_macro"), ("macros.run", "trigger_macro"),
    ("channel_point.toggle", "toggle_channel_point"), ("channel_points.toggle", "toggle_channel_point"),
    ("rotating_scene.start", "rotating_scene_start"), ("rotating_scene.stop", "rotating_scene_stop"), ("rotating_scene.status", "rotating_scene_status"), ("rotating_scene.runtime", "rotating_scene_runtime"),
    ("audio.volume", "set_audio_output_volume"), ("audio.output_volume", "set_audio_output_volume"), ("audio.mute", "set_audio_output_mute"), ("audio.output_mute", "set_audio_output_mute"),
    ("audio.preset", "audio_preset_apply"), ("audio.apply_preset", "audio_preset_apply"),
    ("obs.scene", "obs_set_scene"), ("obs.command", "obs_trigger_command"), ("obs.reload_browsers", "obs_reload_browsers"),
    ("yolobox.toggle", "yolobox_toggle"), ("yolobox.execute", "execute_yolobox"), ("yolobox.preview", "yolobox_preview"),
    ("twitch.timeout", "twitch_timeout"), ("twitch.ban", "twitch_ban"), ("twitch.unban", "twitch_unban"), ("twitch.warn", "twitch_warn"), ("twitch.clear_chat", "twitch_clear_chat"),
    ("twitch.delete_message", "twitch_delete_message"), ("twitch.moderator", "twitch_moderator"), ("twitch.vip", "twitch_vip"), ("twitch.shield_mode", "twitch_shield_mode"),
    ("twitch.slow_chat", "twitch_slow_chat"), ("twitch.emote_only", "twitch_emote_only"), ("twitch.followers_only", "twitch_followers_only"), ("twitch.subscribers_only", "twitch_subscribers_only"),
    ("twitch.unique_chat", "twitch_unique_chat"), ("twitch.user_info", "twitch_user_info"),
    ("twitch.moderation.timeout", "twitch_timeout"), ("twitch.moderation.ban", "twitch_ban"), ("twitch.moderation.unban", "twitch_unban"), ("twitch.moderation.warn", "twitch_warn"),
    ("twitch.moderation.clear_chat", "twitch_clear_chat"), ("twitch.moderation.delete_message", "twitch_delete_message"), ("twitch.moderation.moderator", "twitch_moderator"),
    ("twitch.moderation.vip", "twitch_vip"), ("twitch.moderation.shield_mode", "twitch_shield_mode"),
    ("twitch.chat.slow", "twitch_slow_chat"), ("twitch.chat.slow_chat", "twitch_slow_chat"), ("twitch.chat.emote_only", "twitch_emote_only"), ("twitch.chat.followers_only", "twitch_followers_only"),
    ("twitch.chat.subscribers_only", "twitch_subscribers_only"), ("twitch.chat.unique", "twitch_unique_chat"), ("twitch.chat.unique_chat", "twitch_unique_chat"),
    ("music_prev", "music_back"), ("music_previous", "music_back"),
];

const TWITCH_MODERATION: &[(&str, &str)] = &[("timeout", "twitch_timeout"), ("ban", "twitch_ban"), ("unban", "twitch_unban"), ("warn", "twitch_warn"), ("clear_chat", "twitch_clear_chat"),
    ("delete_message", "twitch_delete_message"), ("moderator", "twitch_moderator"), ("vip", "twitch_vip"), ("shield_mode", "twitch_shield_mode")];
const TWITCH_CHAT: &[(&str, &str)] = &[("slow", "twitch_slow_chat"), ("slow_chat", "twitch_slow_chat"), ("emote_only", "twitch_emote_only"), ("followers_only", "twitch_followers_only"),
    ("subscribers_only", "twitch_subscribers_only"), ("unique", "twitch_unique_chat"), ("unique_chat", "twitch_unique_chat")];

fn alias(key: &str) -> Option<&'static str> { ALIASES.iter().find(|(name, _)| *name == key).map(|(_, method)| *method) }

/// The method a section/action pair stands for; per section the table of TS `normalizeCloudApiMethod`.
fn section_method(section: &str, action: &str) -> Option<&'static str> {
    let find = |table: &[(&str, &'static str)]| table.iter().find(|(name, _)| *name == action).map(|(_, method)| *method);
    match section {
        "music" => find(&[("play", "music_play"), ("pause", "music_pause"), ("toggle", "music_toggle_pause"), ("toggle_pause", "music_toggle_pause"), ("next", "music_next"), ("previous", "music_back"),
            ("back", "music_back"), ("volume", "music_volume"), ("shuffle", "music_shuffle"), ("loop", "music_loop"), ("songrequest_toggle", "music_songrequest_toggle"),
            ("song_requests_toggle", "music_songrequest_toggle"), ("play_song", "music_play_song"), ("song_requests", "music_song_requests"), ("song_request_remove", "music_song_request_remove"),
            ("remove_song_request", "music_song_request_remove")]),
        "giveaway" => find(&[("start", "start_giveaway"), ("stop", "stop_giveaway"), ("remove_user", "remove_giveaway_user")]),
        "interactions" | "interaction" => find(&[("remove", "remove_interaction"), ("trigger", "trigger_interaction")]),
        "auto_macros" | "auto_macro" => find(&[("toggle", "toggle_auto_macro")]),
        "macros" | "macro" => find(&[("run", "trigger_macro")]),
        "channel_points" | "channel_point" => find(&[("toggle", "toggle_channel_point")]),
        "rotating_scene" | "rotating_scenes" => find(&[("start", "rotating_scene_start"), ("stop", "rotating_scene_stop")]),
        "audio" => find(&[("volume", "set_audio_output_volume"), ("output_volume", "set_audio_output_volume"), ("mute", "set_audio_output_mute"), ("output_mute", "set_audio_output_mute"),
            ("preset", "audio_preset_apply"), ("apply_preset", "audio_preset_apply")]),
        "obs" => find(&[("scene", "obs_set_scene"), ("command", "obs_trigger_command"), ("reload_browsers", "obs_reload_browsers")]),
        "yolobox" => find(&[("toggle", "yolobox_toggle"), ("execute", "execute_yolobox"), ("preview", "yolobox_preview")]),
        "twitch" => find(&[("timeout", "twitch_timeout"), ("ban", "twitch_ban"), ("unban", "twitch_unban"), ("warn", "twitch_warn"), ("clear_chat", "twitch_clear_chat"), ("delete_message", "twitch_delete_message"),
            ("moderator", "twitch_moderator"), ("vip", "twitch_vip"), ("shield_mode", "twitch_shield_mode"), ("slow", "twitch_slow_chat"), ("slow_chat", "twitch_slow_chat"), ("emote_only", "twitch_emote_only"),
            ("followers_only", "twitch_followers_only"), ("subscribers_only", "twitch_subscribers_only"), ("unique", "twitch_unique_chat"), ("unique_chat", "twitch_unique_chat"), ("user_info", "twitch_user_info")]),
        "twitch_moderation" => find(TWITCH_MODERATION),
        "twitch_chat" => find(TWITCH_CHAT),
        _ => None,
    }
}

/// TS `normalizeCloudApiMethod`.
pub fn normalize_method(section: &str, action: &str, explicit: &str) -> String {
    let direct = explicit.trim().to_lowercase();
    if !direct.is_empty() { return alias(&direct).map_or(direct, str::to_owned); }
    let (section, action) = (section.trim().to_lowercase(), action.trim().to_lowercase());
    if action.is_empty() { return String::new(); }
    // The cloud may send a qualified action such as `macro.run` directly.
    if let Some(method) = alias(&action) { return method.to_owned(); }
    let known = section_method(&section, &action);
    // A real websocket method is used unchanged.
    if action.contains('_') && known.is_none() { return action; }
    known.map_or(action, str::to_owned)
}

/// TS `normalizeCloudApiParams`.
pub fn normalize_params(method: &str, payload: &Value) -> Value {
    let mut params: Map<String, Value> = payload.as_object().cloned().unwrap_or_default();
    let missing = |params: &Map<String, Value>, key: &str| !params.contains_key(key);
    let strings = |params: &Map<String, Value>, keys: &[&str]| first_string(keys.iter().map(|key| params.get(*key)));
    if method == "trigger_macro" && !params.get("macro").is_some_and(js::truthy) {
        let value = strings(&params, &["id", "name"]);
        params.insert("macro".into(), Value::String(value));
    }
    if method == "toggle_auto_macro" && missing(&params, "enable") && params.contains_key("enabled") {
        let value = js::truthy(&params["enabled"]);
        params.insert("enable".into(), Value::Bool(value));
    }
    if method == "set_audio_output_mute" && missing(&params, "muted") && params.contains_key("enabled") {
        let value = js::truthy(&params["enabled"]);
        params.insert("muted".into(), Value::Bool(value));
    }
    if method.starts_with("twitch_") && missing(&params, "user") {
        let value = strings(&params, &["login", "user_login", "username", "user_id", "target"]);
        params.insert("user".into(), Value::String(value));
    }
    if method == "twitch_delete_message" && missing(&params, "message_id") {
        let value = strings(&params, &["messageId", "id"]);
        params.insert("message_id".into(), Value::String(value));
    }
    if ["twitch_moderator", "twitch_vip"].contains(&method) && missing(&params, "action") && params.contains_key("enabled") {
        let value = if js::truthy(&params["enabled"]) { "add" } else { "remove" };
        params.insert("action".into(), json_str(value));
    }
    Value::Object(params)
}

fn json_str(text: &str) -> Value { Value::String(text.to_owned()) }

/// CAVA stays local-only.
pub fn is_suppressed_update(method: &str) -> bool { method.to_lowercase().contains("cava") }

/// TS `stripCloudSuppressedData`: drops every key that mentions cava.
pub fn strip_suppressed(value: &Value) -> Value {
    match value {
        Value::Array(list) => Value::Array(list.iter().map(strip_suppressed).collect()),
        Value::Object(map) => Value::Object(map.iter().filter(|(key, _)| !key.to_lowercase().contains("cava")).map(|(key, entry)| (key.clone(), strip_suppressed(entry))).collect()),
        other => other.clone(),
    }
}

/// TS `createCloudDelta`: a JSON merge style delta. Objects are diffed recursively, arrays are
/// atomic (the latest complete array is sent), removed keys become `null`.
pub fn create_delta(previous: &Value, next: &Value) -> Option<Value> {
    if previous == next { return None; }
    match (previous, next) {
        (Value::Object(previous), Value::Object(next)) => {
            let mut delta = Map::new();
            for (key, value) in next {
                if let Some(child) = create_delta(previous.get(key).unwrap_or(&Value::Null), value) {
                    delta.insert(key.clone(), child);
                } else if !previous.contains_key(key) {
                    // A new key that is `null` itself still has to be told.
                    delta.insert(key.clone(), Value::Null);
                }
            }
            for key in previous.keys() { if !next.contains_key(key) { delta.insert(key.clone(), Value::Null); } }
            (!delta.is_empty()).then_some(Value::Object(delta))
        }
        _ => Some(next.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn methods_are_normalized() {
        assert_eq!(normalize_method("", "", "Music.Play"), "music_play");
        assert_eq!(normalize_method("", "", "obs_set_scene"), "obs_set_scene");
        assert_eq!(normalize_method("music", "previous", ""), "music_back");
        assert_eq!(normalize_method("", "macro.run", ""), "trigger_macro");
        assert_eq!(normalize_method("twitch_chat", "slow", ""), "twitch_slow_chat");
        assert_eq!(normalize_method("x", "some_real_method", ""), "some_real_method");
        assert_eq!(normalize_method("x", "", ""), "");
    }

    #[test]
    fn params_get_the_names_the_apis_read() {
        assert_eq!(normalize_params("trigger_macro", &json!({"id": " m "})), json!({"id": " m ", "macro": "m"}));
        assert_eq!(normalize_params("twitch_ban", &json!({"login": "bob"}))["user"], "bob");
        assert_eq!(normalize_params("twitch_vip", &json!({"enabled": false, "user": "x"}))["action"], "remove");
        assert_eq!(normalize_params("set_audio_output_mute", &json!({"enabled": 1}))["muted"], true);
        assert_eq!(normalize_params("x", &json!(null)), json!({}));
    }

    #[test]
    fn deltas_merge_objects_and_replace_arrays() {
        assert_eq!(create_delta(&json!({"a": 1, "b": {"c": 1, "d": 2}, "l": [1]}), &json!({"a": 1, "b": {"c": 1, "d": 3}, "l": [1, 2]})), Some(json!({"b": {"d": 3}, "l": [1, 2]})));
        assert_eq!(create_delta(&json!({"a": 1, "b": 2}), &json!({"a": 1})), Some(json!({"b": null})));
        assert_eq!(create_delta(&json!({"a": 1}), &json!({"a": 1})), None);
        assert_eq!(create_delta(&json!(1), &json!(2)), Some(json!(2)));
        assert_eq!(create_delta(&json!({}), &json!({"n": null})), Some(json!({"n": null})));
    }

    #[test]
    fn cava_never_reaches_the_cloud() {
        assert!(is_suppressed_update("notify_cava_update") && !is_suppressed_update("notify_music_update"));
        assert_eq!(strip_suppressed(&json!({"a": 1, "Cava": {"x": 1}, "b": [{"cavaData": 1, "c": 2}]})), json!({"a": 1, "b": [{"c": 2}]}));
    }
}
