//! Cached channel / stream / category data (TS helper/TwitchDataHelper.ts).
//!
//! Panels get it as `notify_twitch_data`; macros read the raw cache as `${twitch.channel...}`,
//! `${twitch.stream...}` and `${twitch.category...}`.
use super::TwitchClient;
use crate::internal::log;
use anyhow::Result;
use serde_json::{json, Map, Value};
use std::{future::Future, sync::{Arc, Mutex, OnceLock}, time::Duration};

/// TS `SchedulerHelper`: EventSub does not publish viewer count changes.
const LIVE_REFRESH: Duration = Duration::from_secs(15);

#[derive(Default)]
struct Cache {
    channel: Option<Value>,
    stream: Option<Value>,
    category: Option<Value>,
    last_notified: String,
}

static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();

fn cache() -> std::sync::MutexGuard<'static, Cache> {
    CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// Registers the `twitch` template root.
pub fn init() {
    crate::macros::context::register("twitch", |_| cached());
    notify(true); // panels get the empty payload from the start, also without Twitch
}

pub(super) fn clear() {
    *cache() = Cache::default();
    notify(true);
}

/// TS `getCachedTwitchData`: only the parts that are known.
pub fn cached() -> Value {
    let cache = cache();
    let mut data = Map::new();
    for (key, value) in [("channel", &cache.channel), ("stream", &cache.stream), ("category", &cache.category)] {
        if let Some(value) = value { data.insert(key.to_owned(), value.clone()); }
    }
    Value::Object(data)
}

pub fn cached_stream() -> Option<Value> { cache().stream.clone() }
pub fn cached_category() -> Option<Value> { cache().category.clone() }

fn payload_of(cache: &Cache) -> Value {
    let live = cache.stream.as_ref().map(|stream| {
        let mut live = stream.as_object().cloned().unwrap_or_default();
        live.insert("viewer_count".into(), stream.get("viewers").filter(|v| !v.is_null()).cloned().unwrap_or(json!(0)));
        live.insert("started_at".into(), stream.get("start_date").filter(|v| !v.is_null()).cloned().unwrap_or(Value::Null));
        Value::Object(live)
    });
    json!({"channel": cache.channel, "category": cache.category, "live": live})
}

/// TS `notifyTwitchData`: unchanged payloads are not pushed again unless forced.
fn notify(force: bool) {
    let payload = {
        let mut cache = cache();
        let payload = payload_of(&cache);
        let serialized = payload.to_string();
        if !force && serialized == cache.last_notified { return; }
        cache.last_notified = serialized;
        payload
    };
    crate::server::registry::notify("notify_twitch_data", payload);
}

/// Twurple `Date` -> `toISOString()`; `None` if unparsable.
pub fn iso_date(value: &str) -> Option<String> {
    let date = chrono::DateTime::parse_from_rfc3339(value).ok()?;
    Some(date.with_timezone(&chrono::Utc).format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
}

fn date_or_raw(value: &Value) -> Value {
    value.as_str().map(|text| iso_date(text).map(Value::String).unwrap_or_else(|| value.clone())).unwrap_or_else(|| value.clone())
}

/// Helix user -> TS `parseUser`.
pub fn parse_user(user: &Value) -> Value {
    json!({
        "id": user["id"], "name": user["login"], "display_name": user["display_name"], "description": user["description"],
        "profile_picture_url": user["profile_image_url"], "offline_placeholder_url": user["offline_image_url"],
        "creation_date": date_or_raw(&user["created_at"]), "type": user["type"], "broadcaster_type": user["broadcaster_type"],
    })
}

/// Helix stream -> TS `parseStream`.
pub fn parse_stream(stream: &Value) -> Value {
    json!({
        "id": stream["id"], "user_id": stream["user_id"], "user_name": stream["user_login"], "user_display_name": stream["user_name"],
        "game_id": stream["game_id"], "game_name": stream["game_name"], "title": stream["title"], "type": stream["type"],
        "start_date": date_or_raw(&stream["started_at"]), "viewers": stream["viewer_count"], "language": stream["language"],
        "thumbnail_url": stream["thumbnail_url"], "tags": stream.get("tags").filter(|t| !t.is_null()).cloned().unwrap_or(json!([])),
        "is_mature": stream["is_mature"],
    })
}

/// Helix game -> TS `parseCategory`.
pub fn parse_category(game: &Value) -> Value {
    json!({"id": game["id"], "name": game["name"], "box_art_url": game["box_art_url"]})
}

pub async fn update_channel(client: &TwitchClient) -> Result<Option<Value>> {
    log::regular("update twitch channel data");
    let user = client.user_by_id(&client.control_user_id).await?.map(|user| parse_user(&user));
    {
        let mut cache = cache();
        if !super::is_current(client) { return Ok(None); }
        cache.channel = user.clone();
    }
    notify(false);
    Ok(user)
}

pub async fn update_stream(client: &TwitchClient) -> Result<Option<Value>> {
    log::regular("update twitch stream data");
    let stream = client.stream_by_user_id(&client.control_user_id).await?.map(|stream| parse_stream(&stream));
    {
        let mut cache = cache();
        if !super::is_current(client) { return Ok(None); }
        cache.stream = stream.clone();
    }
    notify(false);
    Ok(stream)
}

pub async fn update_category(client: &TwitchClient) -> Result<Option<Value>> {
    log::regular("update twitch category data");
    let has_game = |cache: &Cache| cache.stream.as_ref().and_then(|stream| stream["game_id"].as_str()).is_some_and(|id| !id.is_empty());
    if !has_game(&cache()) { update_stream(client).await?; }
    let game_id = cache().stream.as_ref().and_then(|stream| stream["game_id"].as_str().filter(|id| !id.is_empty()).map(str::to_owned));
    let category = match game_id {
        Some(game_id) => client.game_by_id(&game_id).await?.map(|game| parse_category(&game)),
        None => None,
    };
    {
        let mut cache = cache();
        if !super::is_current(client) { return Ok(None); }
        cache.category = category.clone();
    }
    notify(false);
    Ok(category)
}

/// TS `updateTwitchData`.
pub async fn update_all(client: &TwitchClient) -> Result<()> {
    update_channel(client).await?;
    update_stream(client).await?;
    update_category(client).await?;
    notify(true);
    Ok(())
}

/// Keeps the stream data (viewer count) current while live, until dropped.
pub async fn keep_fresh(client: Arc<TwitchClient>) {
    refresh_while_live(LIVE_REFRESH, || cached_stream().is_some(), || update_stream(&client)).await;
}

/// A failed refresh is only logged: the session ends when one of its workers returns.
async fn refresh_while_live<F: Future<Output = Result<Option<Value>>>>(period: Duration, live: impl Fn() -> bool, refresh: impl Fn() -> F) {
    loop {
        tokio::time::sleep(period).await;
        if !live() { continue; }
        if let Err(error) = refresh().await { log::warn(&format!("twitch live data refresh failed: {error:#}")); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_stream_is_refreshed_only_while_live_and_failures_do_not_end_it() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
        let (live, calls) = (AtomicBool::new(false), AtomicUsize::new(0));
        let worker = refresh_while_live(Duration::from_millis(1), || live.load(SeqCst), || async { calls.fetch_add(1, SeqCst); anyhow::bail!("helix is down") });
        let check = async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            assert_eq!(calls.load(SeqCst), 0, "offline");
            live.store(true, SeqCst);
            while calls.load(SeqCst) < 3 { tokio::time::sleep(Duration::from_millis(1)).await; }
        };
        tokio::select! {
            _ = worker => panic!("the refresh ended"),
            result = tokio::time::timeout(Duration::from_secs(5), check) => result.expect("refreshed again after a failure"),
        }
    }

    #[test]
    fn helix_user_maps_to_ts_parse_user() {
        let user = parse_user(&json!({"id": "1", "login": "me", "display_name": "Me", "description": "d", "profile_image_url": "p",
            "offline_image_url": "o", "created_at": "2020-01-02T03:04:05Z", "type": "", "broadcaster_type": "affiliate"}));
        assert_eq!(user["name"], "me");
        assert_eq!(user["profile_picture_url"], "p");
        assert_eq!(user["creation_date"], "2020-01-02T03:04:05.000Z");
        assert_eq!(user["broadcaster_type"], "affiliate");
    }

    #[test]
    fn helix_stream_maps_to_ts_parse_stream() {
        let stream = parse_stream(&json!({"id": "9", "user_id": "1", "user_login": "me", "user_name": "Me", "game_id": "33", "game_name": "G",
            "title": "t", "type": "live", "started_at": "2026-12-20T10:00:00Z", "viewer_count": 12, "language": "en", "thumbnail_url": "u", "is_mature": false}));
        assert_eq!((&stream["user_name"], &stream["user_display_name"], &stream["viewers"]), (&json!("me"), &json!("Me"), &json!(12)));
        assert_eq!((&stream["start_date"], &stream["tags"]), (&json!("2026-12-20T10:00:00.000Z"), &json!([])));
    }

    #[test]
    fn panel_payload_adds_live_aliases_and_nulls() {
        let offline = payload_of(&Cache::default());
        assert_eq!(offline, json!({"channel": null, "category": null, "live": null}));
        let cache = Cache { stream: Some(json!({"viewers": 5, "start_date": "d", "title": "t"})), ..Default::default() };
        let live = &payload_of(&cache)["live"];
        assert_eq!((&live["viewer_count"], &live["started_at"], &live["title"]), (&json!(5), &json!("d"), &json!("t")));
        let bare = payload_of(&Cache { stream: Some(json!({})), ..Default::default() });
        assert_eq!((&bare["live"]["viewer_count"], &bare["live"]["started_at"]), (&json!(0), &Value::Null));
    }

    #[test]
    fn template_data_only_has_known_parts() {
        // Shared global cache: only check the shape is an object of known keys.
        assert!(cached().as_object().unwrap().keys().all(|key| ["channel", "stream", "category"].contains(&key.as_str())));
    }
}
