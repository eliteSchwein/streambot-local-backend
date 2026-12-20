//! Giveaway lifecycle and panel APIs (TS GiveawayHelper and api/Giveaway).
mod chat;
pub use chat::command;

use crate::{
    abstracts::api::{FnApi, api_error},
    cache,
    config::settings,
    internal::{log, runtime},
    macros::js,
    server::{apis::register, registry},
    twitch::events::trigger_configured_event,
};
use rand::seq::IndexedRandom;
use serde::Serialize;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::Mutex;
use uuid::Uuid;

const CACHE_KEY: &str = "giveaway_state";
const CLEANUP_SECONDS: i64 = 300;
static STATE: Mutex<State> = Mutex::const_new(State::empty());

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct User {
    id: String,
    name: String,
    display_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    profile_picture_url: Option<String>,
}

impl User {
    fn from_value(value: &Value) -> Option<Self> {
        let text = |keys: &[&str]| {
            keys.iter()
                .find_map(|key| value.get(*key).filter(|v| !v.is_null()))
                .map(js::to_string)
        };
        let id = text(&["id"]).filter(|id| !id.is_empty())?;
        let name = text(&["name", "login"]).unwrap_or_default();
        let display_name = text(&["displayName", "display_name"]).unwrap_or_else(|| name.clone());
        let profile_picture_url =
            text(&["profilePictureUrl", "profile_image_url"]).filter(|url| !url.is_empty());
        Some(Self {
            id,
            name,
            display_name,
            profile_picture_url,
        })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct State {
    #[serde(skip)]
    round: Uuid,
    #[serde(skip)]
    cleanup_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    winner: Option<User>,
    giveaway_text: String,
    users: Vec<User>,
    interval: i64,
    current_interval: i64,
    active: bool,
    ends_at: i64,
    last_progress_event_at: i64,
}

impl State {
    const fn empty() -> Self {
        Self {
            round: Uuid::nil(),
            cleanup_at: None,
            winner: None,
            giveaway_text: String::new(),
            users: Vec::new(),
            interval: 0,
            current_interval: 0,
            active: false,
            ends_at: 0,
            last_progress_event_at: 0,
        }
    }

    fn started(text: String, seconds: i64, now: i64) -> Self {
        Self {
            round: Uuid::new_v4(),
            giveaway_text: text,
            interval: seconds,
            current_interval: seconds,
            active: true,
            ends_at: now.saturating_add(seconds.saturating_mul(1000)),
            last_progress_event_at: now,
            ..Self::empty()
        }
    }

    fn restore(value: &Value, now: i64) -> Option<Self> {
        let number = |key| js::to_number(&value[key]).max(0.0) as i64;
        let text = value
            .get("giveawayText")
            .filter(|v| !v.is_null())
            .or_else(|| value.get("content").filter(|v| !v.is_null()))
            .map(js::to_string)
            .unwrap_or_default();
        let stored_deadline = number("endsAt");
        let ends_at = if stored_deadline > 0 {
            stored_deadline
        } else {
            now.saturating_add(number("currentInterval").saturating_mul(1000))
        };
        let current_interval = seconds_remaining(ends_at, now);
        if value["active"] != true || current_interval == 0 || text.is_empty() {
            return None;
        }
        Some(Self {
            round: Uuid::new_v4(),
            cleanup_at: None,
            winner: User::from_value(&value["winner"]),
            giveaway_text: text,
            users: value["users"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(User::from_value)
                .collect(),
            interval: number("interval"),
            current_interval,
            active: true,
            ends_at,
            last_progress_event_at: number("lastProgressEventAt"),
        })
    }

    fn can_enter(&self, now: i64) -> bool {
        self.active && now < self.ends_at
    }

    fn contains(&self, id: &str) -> bool {
        self.users.iter().any(|user| user.id == id)
    }

    fn entry_status(&self, id: &str, round: Uuid, now: i64) -> Result<(), &'static str> {
        if round != self.round || !self.can_enter(now) {
            return Err("giveaway.inactive");
        }
        if self.contains(id) {
            return Err("giveaway.already_registered");
        }
        Ok(())
    }

    fn payload(&self, settings: &Value) -> Value {
        let mut payload = json!(self);
        payload["settings"] = settings.clone();
        payload
    }

    fn notify(&self) {
        registry::notify(
            "notify_giveaway_update",
            self.payload(&settings::section("giveaway")),
        );
    }

    async fn persist(&self) {
        let Some(cache) = cache::giveaway_store() else {
            return;
        };
        let result = if self.round.is_nil() {
            cache.delete(CACHE_KEY).await.map(|_| ())
        } else {
            cache.set(CACHE_KEY, json!(self)).await
        };
        if let Err(error) = result {
            log::warn(&format!("could not save giveaway state: {error}"));
        }
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn seconds_remaining(ends_at: i64, now: i64) -> i64 {
    let ms = ends_at.saturating_sub(now).max(0);
    ms / 1000 + i64::from(ms % 1000 != 0)
}

fn emit(name: &'static str, state: &State, settings: &Value, event: Value, extra: Value) {
    let mut variables = event.as_object().cloned().unwrap_or_default();
    if let Value::Object(extra) = extra {
        variables.extend(extra);
    }
    variables.insert("event".into(), event);
    variables.insert("giveaway".into(), state.payload(settings));
    runtime::spawn(trigger_configured_event(name, variables, None));
}

async fn update(now: i64) {
    let mut state = STATE.lock().await;
    if !state.active {
        if state.cleanup_at.is_some_and(|deadline| now >= deadline) {
            *state = State::empty();
            state.notify();
            state.persist().await;
        }
        return;
    }

    state.current_interval = seconds_remaining(state.ends_at, now);
    let settings = settings::section("giveaway");
    let progress_seconds = js::to_number(&settings["progress_interval_seconds"]).max(0.0) as i64;
    if state.current_interval == 0 {
        state.active = false;
        state.cleanup_at = Some(now + CLEANUP_SECONDS * 1000);
        state.winner = state.users.choose(&mut rand::rng()).cloned();
        let winner = state.winner.as_ref();
        match winner {
            Some(user) => log::regular(&format!("giveaway finished with winner: {}", user.name)),
            None => log::regular("giveaway finished without winner"),
        }
        emit(
            "event_giveaway_end",
            &state,
            &settings,
            json!({
                "reason": "finished", "giveawayText": state.giveaway_text, "totalEntries": state.users.len(),
                "winnerId": winner.map_or("", |user| &user.id), "winnerName": winner.map_or("", |user| &user.name),
                "winnerDisplayName": winner.map_or("", |user| &user.display_name),
            }),
            json!({"winner": winner}),
        );
    } else if progress_seconds > 0
        && now.saturating_sub(state.last_progress_event_at) >= progress_seconds.saturating_mul(1000)
    {
        state.last_progress_event_at = now;
        let progress = if state.interval > 0 {
            (1.0 - state.current_interval as f64 / state.interval as f64).clamp(0.0, 1.0)
        } else {
            0.0
        };
        emit(
            "event_giveaway_progress",
            &state,
            &settings,
            json!({
                "giveawayText": state.giveaway_text, "remainingSeconds": state.current_interval, "totalSeconds": state.interval,
                "progress": progress, "totalEntries": state.users.len(), "endsAt": state.ends_at, "giveawayCommand": settings["giveawayCommand"],
            }),
            Value::Null,
        );
    }
    state.notify();
    state.persist().await;
}

pub async fn init() {
    let mut state = STATE.lock().await;
    if let Some(cache) = cache::giveaway_store() {
        match cache.get(CACHE_KEY).await {
            Ok(Some(value)) => match State::restore(&value, now_ms()) {
                Some(restored) => {
                    log::regular(&format!(
                        "restored active giveaway with {}s remaining",
                        restored.current_interval
                    ));
                    *state = restored;
                }
                None => state.persist().await,
            },
            Ok(None) => {}
            Err(error) => log::warn(&format!("could not restore giveaway state: {error}")),
        }
    }
    state.notify();
    settings::subscribe(|previous, next| {
        if previous["giveaway"] == next["giveaway"] {
            return;
        }
        if previous["giveaway"]["giveawayCommand"] != next["giveaway"]["giveawayCommand"] {
            crate::twitch::commands::rebuild();
        }
        runtime::spawn(async {
            STATE.lock().await.notify();
        });
    });
}

pub fn start_scheduler() {
    runtime::spawn(async {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            update(now_ms()).await;
        }
    });
}

pub fn register_apis() -> Result<(), String> {
    register(FnApi::post(
        "giveaway/start",
        "start_giveaway",
        |data| async move {
            if !js::truthy(&data["content"]) {
                return api_error("missing content");
            }
            if !js::truthy(&data["duration"]) {
                return api_error("missing duration");
            }
            let seconds = (js::to_number(&data["duration"]) * 60.0).floor();
            if !seconds.is_finite() {
                return api_error("duration must be a number");
            }
            let seconds = seconds.max(1.0) as i64;
            let mut state = STATE.lock().await;
            *state = State::started(js::to_string(&data["content"]), seconds, now_ms());
            let settings = settings::section("giveaway");
            log::regular(&format!(
                "giveaway started with text: {} and duration: {seconds}s",
                state.giveaway_text
            ));
            state.notify();
            state.persist().await;
            emit(
                "event_giveaway_start",
                &state,
                &settings,
                json!({
                    "giveawayText": state.giveaway_text, "durationSeconds": seconds, "durationMinutes": seconds as f64 / 60.0,
                    "endsAt": state.ends_at, "totalEntries": 0, "giveawayCommand": settings["giveawayCommand"],
                }),
                Value::Null,
            );
            Value::Null
        },
    ))?;
    register(FnApi::get(
        "giveaway/stop",
        "stop_giveaway",
        |_| async move {
            let mut state = STATE.lock().await;
            if state.active {
                log::regular("giveaway stopped");
            }
            *state = State::empty();
            state.notify();
            state.persist().await;
            Value::Null
        },
    ))?;
    register(FnApi::post(
        "giveaway/remove_user",
        "remove_giveaway_user",
        |data| async move {
            if !js::truthy(&data["user"]) {
                return api_error("missing user");
            }
            let id = js::to_string(&data["user"]);
            let mut state = STATE.lock().await;
            state.users.retain(|user| user.id != id);
            state.notify();
            state.persist().await;
            Value::Null
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_ts_state_and_legacy_countdown() {
        let value = json!({"active": true, "giveawayText": "Prize", "endsAt": 3200, "interval": 5, "currentInterval": 5,
            "users": [{"id": "1", "name": "a", "displayName": "A", "profilePictureUrl": "picture"}, {"name": "invalid"}]});
        let state = State::restore(&value, 1000).unwrap();
        let payload = state.payload(&json!({"giveawayCommand": "ticket"}));
        assert_eq!(payload["currentInterval"], 3);
        assert_eq!(payload["users"], json!([value["users"][0]]));
        assert!(payload.get("winner").is_none());
        assert!(payload.get("round").is_none());
        assert!(State::restore(&value, 3200).is_none());
        let legacy = State::restore(
            &json!({"active": true, "content": "Old prize", "currentInterval": 3}),
            1000,
        )
        .unwrap();
        assert_eq!(
            (legacy.giveaway_text.as_str(), legacy.ends_at),
            ("Old prize", 4000)
        );
    }

    #[tokio::test]
    async fn panel_can_start_remove_and_stop_and_receives_the_winner() {
        register_apis().unwrap();
        let rpc = |method, params| async move {
            let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
            crate::server::rpc::handle_text_async(&request.to_string())
                .await
                .unwrap()["params"]
                .clone()
        };
        let snapshot = || registry::get().snapshot("notify_giveaway_update").unwrap();
        assert_eq!(
            rpc("start_giveaway", json!({"content": "Prize"})).await,
            json!({"error": "missing duration"})
        );
        assert_eq!(
            rpc("start_giveaway", json!({"content": "Prize", "duration": 2})).await,
            json!({"status": "okay"})
        );
        assert_eq!(snapshot()["currentInterval"], 120);
        assert_eq!(snapshot()["active"], true);

        let ends_at = {
            let mut state = STATE.lock().await;
            state.users.extend(
                ["1", "2"].map(|id| User::from_value(&json!({"id": id, "name": id})).unwrap()),
            );
            state.ends_at
        };
        assert_eq!(
            rpc("remove_giveaway_user", json!({"user": "1"})).await,
            json!({"status": "okay"})
        );
        assert_eq!(snapshot()["users"].as_array().unwrap().len(), 1);
        update(ends_at).await;
        assert_eq!(snapshot()["winner"]["id"], "2");
        assert_eq!(snapshot()["active"], false);

        // The previous round's cleanup must never reset a replacement giveaway.
        assert_eq!(
            rpc(
                "start_giveaway",
                json!({"content": "Next prize", "duration": 20})
            )
            .await,
            json!({"status": "okay"})
        );
        update(ends_at + CLEANUP_SECONDS * 1000).await;
        assert_eq!(snapshot()["giveawayText"], "Next prize");
        assert_eq!(
            rpc("stop_giveaway", json!({})).await,
            json!({"status": "okay"})
        );
        assert_eq!(snapshot()["active"], false);
        assert_eq!(snapshot()["users"], json!([]));
    }

    #[test]
    fn entry_guard_checks_round_deadline_and_duplicates() {
        let mut state = State::started("Prize".to_owned(), 5, 1000);
        assert_eq!(state.entry_status("1", state.round, 5999), Ok(()));
        assert_eq!(
            state.entry_status("1", state.round, 6000),
            Err("giveaway.inactive")
        );
        assert_eq!(
            state.entry_status("1", Uuid::nil(), 2000),
            Err("giveaway.inactive")
        );
        state.users.push(
            User::from_value(&json!({"id": "1", "login": "a", "display_name": "A"})).unwrap(),
        );
        assert_eq!(
            state.entry_status("1", state.round, 2000),
            Err("giveaway.already_registered")
        );
    }
}
