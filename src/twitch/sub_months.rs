//! Cumulative subscription months per user (TS helper/TwitchSubscriptionDurationHelper.ts).
//!
//! Twitch's API does not tell how long someone has been subscribed, so the value is remembered
//! from sub events and chat badge info, never going down, and persisted in the cache.
use crate::{cache::try_get_cache, internal::log};
use serde_json::{json, Map, Value};
use std::{collections::HashMap, sync::{Mutex, OnceLock}, time::{SystemTime, UNIX_EPOCH}};

const CACHE_KEY: &str = "streambot:twitch:subscription-cumulative-months";

#[derive(Clone, Copy, PartialEq, Debug)]
struct Entry { months: u64, updated_at: u64 }

static DURATIONS: OnceLock<Mutex<HashMap<String, Entry>>> = OnceLock::new();

fn durations() -> std::sync::MutexGuard<'static, HashMap<String, Entry>> {
    DURATIONS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

fn now_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0) }

/// TS `initTwitchSubscriptionDurations`: restore what was persisted.
pub async fn init() {
    let Some(cache) = try_get_cache() else { return };
    match cache.get(CACHE_KEY).await {
        Ok(Some(stored)) => restore(&stored),
        Ok(None) => {}
        Err(error) => log::warn(&format!("failed to restore twitch subscription duration cache: {error}")),
    }
}

fn restore(stored: &Value) {
    // TS stored a JSON string in Redis; accept that as well as an object.
    let parsed = match stored { Value::String(text) => serde_json::from_str(text).unwrap_or(Value::Null), other => other.clone() };
    let Some(entries) = parsed.as_object() else { return };
    let mut durations = durations();
    for (user_id, entry) in entries {
        let months = entry["months"].as_f64().filter(|months| months.is_finite() && *months > 0.0);
        let (false, Some(months)) = (user_id.is_empty(), months) else { continue };
        durations.insert(user_id.clone(), Entry { months: months.floor() as u64, updated_at: entry["updated_at"].as_u64().unwrap_or_else(now_ms) });
    }
}

/// TS `getTwitchSubscriptionMonths`.
pub fn months(user_id: &str) -> Option<u64> { durations().get(user_id).map(|entry| entry.months) }

/// Records a value; false if it was ignored (invalid, or not larger than what is known).
fn record(user_id: &str, months: f64) -> bool {
    let id = user_id.trim();
    if id.is_empty() || !months.is_finite() { return false; }
    let value = months.floor();
    if value < 1.0 { return false; }
    let value = value as u64;
    let mut durations = durations();
    // Never replace a known cumulative value with a smaller one.
    if durations.get(id).is_some_and(|current| current.months >= value) { return false; }
    durations.insert(id.to_owned(), Entry { months: value, updated_at: now_ms() });
    true
}

/// TS `rememberTwitchSubscriptionMonths`.
pub async fn remember(user_id: &str, months: f64) {
    if !record(user_id, months) { return; }
    persist().await;
}

/// TS `rememberTwitchSubscriptionMonthsFromBadgeInfo`: `badge_info` is Twitch's `subscriber`/`founder`
/// badge-info value (the cumulative months).
#[allow(dead_code)] // called by chat message handling and the access requirement helper
pub async fn remember_from_badge_info(user_id: &str, badge_info: &HashMap<String, String>) {
    let Some(raw) = badge_info.get("subscriber").or_else(|| badge_info.get("founder")) else { return };
    if let Ok(months) = raw.trim().parse::<f64>() { remember(user_id, months).await; }
}

async fn persist() {
    let Some(cache) = try_get_cache() else { return };
    let snapshot: Map<String, Value> = durations().iter()
        .map(|(id, entry)| (id.clone(), json!({"months": entry.months, "updated_at": entry.updated_at}))).collect();
    if let Err(error) = cache.set(CACHE_KEY, Value::Object(snapshot)).await {
        log::warn(&format!("failed to persist twitch subscription duration cache: {error}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn months_only_grow_and_invalid_values_are_ignored() {
        assert!(record("sm_user", 3.9));
        assert_eq!(months("sm_user"), Some(3));
        assert!(!record("sm_user", 3.0), "equal is no change");
        assert!(!record("sm_user", 2.0), "smaller never replaces");
        assert!(record(" sm_user ", 12.0));
        assert_eq!(months("sm_user"), Some(12));
        for (id, value) in [("", 5.0), ("sm_other", 0.0), ("sm_other", 0.5), ("sm_other", -1.0), ("sm_other", f64::NAN)] {
            assert!(!record(id, value), "{id:?} {value}");
        }
        assert_eq!(months("sm_other"), None);
    }

    #[test]
    fn restore_accepts_ts_json_string_and_skips_bad_entries() {
        restore(&json!(r#"{"sm_a": {"months": 7.8, "updated_at": 5}, "sm_b": {"months": 0}, "sm_c": {"months": "x"}}"#));
        restore(&json!({"sm_d": {"months": 2}}));
        assert_eq!((months("sm_a"), months("sm_b"), months("sm_c"), months("sm_d")), (Some(7), None, None, Some(2)));
    }
}
