//! The `music` macro channel (TS MusicMacroTask).
use super::api::{enabled_or_state, number_of};
use crate::{abstracts::macro_task::{MacroTask, TaskFuture, Variables}, internal::log};
use serde_json::{json, Value};

pub struct MusicMacroTask;

impl MacroTask for MusicMacroTask {
    fn channel(&self) -> &'static str { "music" }

    fn handle<'a>(&'a self, method: &'a str, data: Value, variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            log::regular(&format!("trigger music: {method}"));
            let toggled = enabled_or_state(&data);
            match method {
                "play" => super::play().await,
                "pause" => super::pause().await,
                "toggle_pause" | "toggle" => super::toggle_pause().await,
                "next" => super::next().await,
                "back" | "previous" | "prev" => super::back().await,
                "stop" => super::stop_playback().await,
                "reload" => super::reload_player(data["restore_state"] == json!(true) || data["restoreState"] == json!(true)).await,
                "volume" => {
                    let volume = number_of(&data, &["volume", "value"]);
                    if volume.is_finite() { super::set_volume(volume).await } else { log::warn("music volume requires volume") }
                }
                "volume_relative" | "relative_volume" => {
                    let volume = number_of(&data, &["volume", "value", "delta"]);
                    if volume.is_finite() { super::set_relative_volume(volume).await } else { log::warn("music volume_relative requires volume") }
                }
                "play_song" | "song" => { super::play_song(&data).await; }
                "shuffle" => match toggled { None => super::toggle_shuffle().await, Some(value) => super::set_shuffle(&value).await },
                "loop" | "loop_playlist" => match toggled { None => super::toggle_loop().await, Some(value) => super::set_loop(&value).await },
                "loop_file" => match toggled { None => super::toggle_loop_file().await, Some(value) => super::set_loop_file(&value).await },
                "song_request" => super::song_request::request_task(&data, variables).await,
                "song_request_toggle" | "toggle_song_request" => super::song_request::toggle_task(variables).await,
                other => log::warn(&format!("invalid music method: {other}")),
            }
            Ok(())
        })
    }
}
