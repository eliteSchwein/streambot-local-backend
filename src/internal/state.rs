use std::sync::RwLock;

pub static STARTUP_STAGE: RwLock<&str> = RwLock::new("unknown");
pub static BACKEND_READY: RwLock<bool> = RwLock::new(false);
pub static UNREADY_MESSAGE: RwLock<String> = RwLock::new(String::new());
pub static IS_SAVING: RwLock<bool> = RwLock::new(false);

pub fn reset() {
    set_stage("unknown");
    set_ready(false);
    *IS_SAVING.write().unwrap() = false;
}
/// Boot stages in order (TS `BOOT_STAGES`); the progress is step n of this many.
pub const BOOT_STAGES: [&str; 28] = [
    "loading_web_components", "loading_integrations", "connecting_cloud", "loading_cache", "loading_web_content", "loading_variables",
    "starting_ollama", "loading_system_components", "starting_twitch_bot", "connecting_obs", "connecting_yolobox", "fetching_game_info",
    "starting_schedulers", "initializing_macros", "sending_default_wled_colors", "starting_audio", "updating_system_information",
    "reading_assets_folder", "starting_watchers", "starting_gpio", "starting_neopixel", "loading_tts_voices", "updating_obs_filters",
    "starting_auto_macros", "loading_scene_rotations", "starting_music_player", "updating_event_index", "finished",
];

/// Sets the stage and publishes it as `notify_bootup_stage` (TS `setStage`).
pub fn set_stage(stage: &'static str) {
    *STARTUP_STAGE.write().unwrap() = stage;
    crate::server::registry::notify("notify_bootup_stage", bootup_state());
}

/// `{stage, ready, step, total}` of `notify_bootup_stage`; step 0 for stages outside the boot list.
pub fn bootup_state() -> serde_json::Value {
    let stage = *STARTUP_STAGE.read().unwrap();
    let step = BOOT_STAGES.iter().position(|known| *known == stage).map_or(0, |index| index + 1);
    serde_json::json!({"stage": stage, "ready": *BACKEND_READY.read().unwrap(), "step": step, "total": BOOT_STAGES.len()})
}
pub fn is_ready() -> bool { *BACKEND_READY.read().unwrap() }
pub fn set_ready(ready: bool) { *BACKEND_READY.write().unwrap() = ready; }
pub fn status() -> serde_json::Value {
    serde_json::json!({
        "bootup_stage": *STARTUP_STAGE.read().unwrap(),
        "ready": *BACKEND_READY.read().unwrap(),
    })
}

/// Why connections are refused right now (TS `getUnreadyMessage`).
pub fn unready_message() -> String {
    let message = UNREADY_MESSAGE.read().unwrap().clone();
    if message.is_empty() { "Backend Loading".to_owned() } else { message }
}
pub fn set_unready_message(message: &str) { *UNREADY_MESSAGE.write().unwrap() = message.to_owned(); }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_count_from_one_and_unknown_stages_are_zero() {
        set_stage("loading_web_components");
        assert_eq!(bootup_state()["step"], 1);
        set_stage("finished");
        assert_eq!((bootup_state()["step"].clone(), bootup_state()["total"].clone()), (serde_json::json!(28), serde_json::json!(28)));
        set_stage("stopping");
        assert_eq!(bootup_state()["step"], 0);
    }
}
