//! What moderators may do through the cloud. Everything that is not listed is refused, so a new API of
//! the bot stays local until it is added here. The list is what the cloud panel offers.
use serde_json::{json, Value};

/// Method names after `normalize_method`.
const METHODS: &[&str] = &[
    "status",
    "music_play", "music_pause", "music_next", "music_back", "music_shuffle", "music_loop", "music_volume", "music_song_request_remove",
    "remove_interaction", "toggle_auto_macro", "trigger_macro", "toggle_channel_point", "rotating_scene_start", "rotating_scene_stop",
    "set_volume", "set_link_volume", "set_per_link_control", "set_audio_output_volume", "set_audio_output_mute",
    // Only microphones the streamer has released, see `webcam::microphones::update_remote`.
    "microphone_remote_update",
    "obs_trigger_command", "execute_yolobox",
    "twitch_timeout", "twitch_ban", "twitch_unban", "twitch_warn", "twitch_clear_chat", "twitch_delete_message", "twitch_shield_mode", "twitch_slow_chat",
    "twitch_emote_only", "twitch_followers_only", "twitch_subscribers_only", "twitch_unique_chat", "twitch_user_info",
];

/// OBS would also stop the stream, change its settings or create sources.
const OBS_REQUESTS: &[&str] = &["SetCurrentProgramScene", "SetSceneItemEnabled", "SetInputMute", "SetInputVolume", "SetInputAudioBalance"];

/// Not `order_live_status`: it starts and stops the stream.
const YOLOBOX_ORDERS: &[&str] = &["order_director_change", "order_material_change", "order_mixer_change", "order_tab_change"];

pub fn is_allowed(method: &str, params: &Value) -> bool {
    let one_of = |key: &str, list: &[&str]| params[key].as_str().is_some_and(|value| list.contains(&value));
    METHODS.contains(&method) && match method {
        "obs_trigger_command" => one_of("method", OBS_REQUESTS),
        "execute_yolobox" => one_of("orderID", YOLOBOX_ORDERS),
        _ => true,
    }
}

/// A macro may use its variables in commands and requests, so the cloud only chooses which macro runs.
pub fn limit_params(method: &str, params: Value) -> Value {
    if method == "trigger_macro" { json!({"macro": params["macro"]}) } else { params }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::shared::{normalize_method, normalize_params};

    fn allowed(section: &str, action: &str, payload: Value) -> bool {
        let method = normalize_method(section, action, "");
        is_allowed(&method, &normalize_params(&method, &payload))
    }

    #[test]
    fn everything_the_cloud_panel_sends_is_allowed() {
        for action in ["music.play", "music.pause", "music.next", "music.prev", "music.shuffle", "music.loop", "music.volume", "music_song_request_remove", "interaction.remove",
            "auto_macro.toggle", "macro.run", "channel_point.toggle", "rotating_scene.start", "rotating_scene.stop", "set_volume", "set_link_volume", "set_per_link_control",
            "set_audio_output_volume", "set_audio_output_mute", "microphone_remote_update", "twitch_timeout", "twitch_ban", "twitch_unban", "twitch_warn", "twitch_user_info"] {
            assert!(allowed("", action, json!({})), "{action}");
        }
        assert!(allowed("music", "play", json!({})));
        for request in OBS_REQUESTS { assert!(allowed("obs", "obs.command", json!({"method": request})), "{request}"); }
        for order in YOLOBOX_ORDERS { assert!(allowed("yolobox", "yolobox.execute", json!({"orderID": order, "data": {}})), "{order}"); }
    }

    #[test]
    fn everything_else_is_refused() {
        for action in ["settings_get", "settings_save", "macro_delete", "variables_set", "media_delete", "obs_add", "cloud_kick_moderator", "mcp_token_create", "webcam_microphone_update", "webcam_get", "Dashboard_Card_run",
            "twitch_moderator", "twitch.vip", "interaction.trigger", "yolobox.toggle", "no_such_method", " SETTINGS_GET "] {
            assert!(!allowed("macros", action, json!({})), "{action}");
        }
        for request in [json!("StopStream"), json!("SetStreamServiceSettings"), json!("CreateInput"), json!("setinputmute"), json!(["SetInputMute"]), Value::Null] {
            assert!(!allowed("obs", "obs.command", json!({"method": request})), "{request}");
        }
        assert!(!allowed("yolobox", "yolobox.execute", json!({"orderID": "order_live_status", "data": {"status": "stop"}})));
    }

    #[test]
    fn a_macro_gets_no_variables_from_the_cloud() {
        assert_eq!(limit_params("trigger_macro", json!({"macro": "m", "variables": {"a": 1}, "eventUuid": "x"})), json!({"macro": "m"}));
        assert_eq!(limit_params("music_volume", json!({"volume": 5})), json!({"volume": 5}));
    }
}
