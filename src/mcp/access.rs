//! Which bot APIs `call_api` offers to which profile. An API that is not listed here needs full access.
//! Left out on purpose below full access: the file operations (their own tools check the paths, the
//! APIs would delete whole folders), `users_get` (it can create users) and everything whose answer
//! can hold secrets (`settings_get`, `webcam_get`, ...).
use super::tokens::Profile::{self, FullAccess, ReadOnly, Standard};
use crate::server::apis;
use serde_json::{json, Value};

/// `(method, profile, parameters)`; the parameters are a hint for the client.
const APIS: &[(&str, Profile, &str)] = &[
    ("status", ReadOnly, ""),
    ("update_state", ReadOnly, ""), ("update_refresh", ReadOnly, ""),
    ("users_list", ReadOnly, "search, sort (last_seen|messages|name), limit, offset"),
    ("currencies_list", ReadOnly, ""), ("currencies_top", ReadOnly, "currency, limit"),
    ("variables_list", ReadOnly, ""), ("variables_get", ReadOnly, "key"),
    ("music_status", ReadOnly, ""), ("music_playlist", ReadOnly, "search, show_all"), ("music_song_requests", ReadOnly, ""),
    ("events_list", ReadOnly, ""), ("interaction_list", ReadOnly, ""), ("interaction_log", ReadOnly, "search, only_money, only_variables, limit, offset"), ("obs_scenes", ReadOnly, ""),
    ("channel_points", ReadOnly, ""), ("rotating_scene_status", ReadOnly, ""), ("macro_template_variables", ReadOnly, "context, name"),
    ("category_library_list", ReadOnly, ""), ("category_library_get", ReadOnly, "id"),
    ("overlay_custom_style_list", ReadOnly, ""), ("overlay_custom_style_get", ReadOnly, "path"), ("overlay_fonts_list", ReadOnly, ""),
    ("dashboard_card_cards", ReadOnly, ""),
    ("system_storage", ReadOnly, ""), ("twitch_eventsub_status", ReadOnly, ""), ("twitch_user_info", ReadOnly, "user"),

    ("commands_toggle", Standard, "like the switch in the panel"), ("toggle_channel_point", Standard, "like the switch in the panel"), ("toggle_auto_macro", Standard, "name, enable"),
    ("macro_create_folder", Standard, "path, name"), ("overlay_create_folder", Standard, "path, name"), ("media_create_folder", Standard, "path, name"),
    ("media_compress", Standard, "path"), ("media_delete_compressed", Standard, "path"),
    ("users_update", Standard, "id, notes, assets_enabled, assets [{asset, enabled}]"), ("users_balance", Standard, "id, currency, method (add|remove|set), amount"),
    ("interaction_log_revert", Standard, "id (of a transaction in interaction_log), partial (take what is left when the user spent it)"),
    ("interaction_log_revert_variable", Standard, "key (of an entry in interaction_log), index (of the change in its variables), overwrite (also when the variable has changed since)"),
    ("users_delete", Standard, "id"), ("currencies_save", Standard, "id (to change one), key, name, ..."),
    ("variables_set", Standard, "key, value, to_file"), ("variables_delete", Standard, "key, from_file"),
    ("category_library_save", Standard, "the category from category_library_get, changed"), ("category_library_delete", Standard, "id"), ("category_library_refresh", Standard, "id"),
    ("overlay_custom_style_save", Standard, "path, content"), ("overlay_custom_style_delete", Standard, "path"),

    ("dashboard_card_save", Standard, "path (empty for a new card), card"),

    ("dashboard_card_run", FullAccess, "card (file), control (id), value"),
    ("trigger_macro", FullAccess, "macro, variables"), ("events_simulate", FullAccess, "configName, event"),
    ("trigger_interaction", FullAccess, "macro and/or asset, variables, name"), ("remove_interaction", FullAccess, "uuid"),
    ("timer", FullAccess, "state (start|add_time|reduce_time|pause|...), data {name, time}"), ("toggle_element", FullAccess, "target, state (enable|disable|toggle)"),
    ("toggle_test_mode", FullAccess, "active"), ("set_color", FullAccess, "color"), ("set_game", FullAccess, "game_id"), ("category_library_activate", FullAccess, "id"),
    ("rotating_scene_start", FullAccess, "name"), ("rotating_scene_stop", FullAccess, ""), ("obs_set_scene", FullAccess, "sceneName or sceneUuid"),
    ("set_volume", FullAccess, "interface, volume (0 to 1)"), ("set_audio_output_volume", FullAccess, "output, volume (0 to 1)"), ("set_audio_output_mute", FullAccess, "output, muted"),
    ("link_sink", FullAccess, "interface, output, unlink"), ("set_link_volume", FullAccess, "interface, output, volume (0 to 1)"), ("set_per_link_control", FullAccess, "interface, enabled"),
    ("audio_preset_save", FullAccess, "name, include_volumes, include_outputs"), ("audio_preset_delete", FullAccess, "name"),
    ("audio_preset_apply", FullAccess, "name"), ("users_reset_greetings", FullAccess, ""), ("currencies_delete", FullAccess, "id"),
    ("shield", FullAccess, "state (activate|deactivate|toggle)"), ("twitch_ban", FullAccess, "user, reason"), ("twitch_unban", FullAccess, "user"),
    ("twitch_timeout", FullAccess, "user, duration (seconds), reason"), ("twitch_warn", FullAccess, "user, reason"), ("twitch_delete_message", FullAccess, "message_id"),
    ("twitch_moderator", FullAccess, "user, action (add|remove)"), ("twitch_vip", FullAccess, "user, action (add|remove)"), ("twitch_shield_mode", FullAccess, "enabled"),
    ("twitch_slow_chat", FullAccess, "enabled, delay (seconds)"), ("twitch_followers_only", FullAccess, "enabled, delay (minutes)"),
    ("twitch_emote_only", FullAccess, "enabled"), ("twitch_subscribers_only", FullAccess, "enabled"), ("twitch_unique_chat", FullAccess, "enabled"),
];

/// The lowest profile that can add, change or delete files of this kind. The player queues a new song
/// at once, so changing the music acts on the stream.
pub fn file_changes(kind: &str) -> Profile { if kind == "music" { FullAccess } else { Standard } }

/// APIs no profile can call, by the start of their name. A token must not create or change others, and
/// only the owner installs updates.
const REFUSED: &[(&str, &str)] = &[("mcp_", "tokens are only managed in the admin panel"), ("update", "updates are only installed in the admin panel")];

fn listed(method: &str) -> Option<&'static (&'static str, Profile, &'static str)> { APIS.iter().find(|(name, _, _)| *name == method) }

/// The lowest profile that can call `method`, or why none can.
fn required(method: &str) -> Result<Profile, &'static str> {
    if let Some((_, profile, _)) = listed(method) { return Ok(*profile); }
    match REFUSED.iter().find(|(prefix, _)| method.starts_with(prefix) && method != "update_config") { Some((_, reason)) => Err(reason), None => Ok(FullAccess) }
}

pub fn check(profile: Profile, method: &str) -> Result<(), String> {
    if required(method)? > profile { return Err(format!("the profile of this token does not allow {method}")); }
    Ok(())
}

/// The APIs a profile can call.
pub fn list(profile: Profile) -> Value {
    let mut methods: Vec<String> = apis::all().iter().filter_map(|api| api.websocket_method()).filter(|method| check(profile, method).is_ok()).map(str::to_owned).collect();
    methods.sort();
    let methods: Vec<Value> = methods.into_iter().map(|method| match listed(&method) {
        Some((_, _, parameters)) => json!({"method": method, "parameters": parameters}),
        None => json!({"method": method}),
    }).collect();
    json!({"methods": methods})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_limit_the_apis() {
        for method in ["users_list", "currencies_list", "update_refresh"] { assert!(check(ReadOnly, method).is_ok(), "{method}"); }
        for method in ["users_balance", "variables_set", "currencies_save"] { assert!(check(ReadOnly, method).is_err() && check(Standard, method).is_ok(), "{method}"); }
        // Live actions, secrets, unguarded file operations and anything unknown.
        for method in ["trigger_macro", "dashboard_card_run", "dashboard_card_delete", "settings_get", "webcam_get", "cloud_status", "users_get", "macro_delete", "media_delete", "overlay_move", "currencies_delete", "music_next", "music_playlist_delete", "set_volume", "audio_preset_save", "audio_preset_delete", "users_reset_greetings", "brand_new_api"] {
            assert!(check(Standard, method).is_err() && check(FullAccess, method).is_ok(), "{method}");
        }
        for method in ["mcp_token_create", "mcp_token_profile", "update", "update_all"] { assert!(check(FullAccess, method).unwrap_err().contains("admin panel"), "{method}"); }
        assert!(check(FullAccess, "update_config").is_ok());
        let mut names: Vec<_> = APIS.iter().map(|(name, _, _)| name).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), APIS.len(), "every API is listed once");
    }
}
