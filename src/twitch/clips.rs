//! Twitch clips (TS `StreamerClipCacheHelper`, `RandomClipsHelper`): a cache of the streamer's own
//! clips (refreshed every 15 s) and the random clip player, which sends clips to the overlay as
//! `notify_random_clips` and moves on when each one has played. The overlay loads the video from
//! `/api/random-clips/media/<id>` (see `clip_media.rs`).
use super::client::TwitchClient;
use crate::{cache, internal::{log, runtime}, macros::js, server::registry};
use anyhow::Result;
use chrono::{DateTime, SecondsFormat, Utc};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use reqwest::Method;
use serde_json::{json, Value};
use std::{sync::{Mutex, MutexGuard}, time::Duration};
use tokio::task::AbortHandle;

const MAX_CLIPS: usize = 300;
const POOL_CACHE_PREFIX: &str = "streambot:random-clips:";
const STREAMER_CACHE_PREFIX: &str = "streambot:twitch:streamer-clips:";
const POOL_TTL_MS: i64 = 10 * 60 * 1000;
const RECENT_HISTORY: usize = 10;
const REFRESH_PERIOD: Duration = Duration::from_secs(15);

fn now_ms() -> i64 { Utc::now().timestamp_millis() }

// ---- clips ------------------------------------------------------------------------------------

/// `Date.prototype.toISOString` of a Helix timestamp (`...Z` becomes `....000Z`); unparsable text stays.
fn iso(created: &str) -> String {
    DateTime::parse_from_rfc3339(created).map_or_else(|_| created.to_owned(), |time| time.with_timezone(&Utc).to_rfc3339_opts(SecondsFormat::Millis, true))
}

fn text(clip: &Value, key: &str) -> String { clip.get(key).filter(|value| !value.is_null()).map(js::to_string).unwrap_or_default() }

fn count(clip: &Value, key: &str) -> Value { js::number(clip.get(key).map_or(0.0, js::to_number)) }

/// TS `toCachedClip` / `twitchClipToCachedClip`, from a Helix clip.
pub fn to_cached_clip(clip: &Value) -> Value {
    json!({
        "id": text(clip, "id"), "url": text(clip, "url"), "embed_url": text(clip, "embed_url"), "title": text(clip, "title"),
        "broadcaster_id": text(clip, "broadcaster_id"), "broadcaster_name": text(clip, "broadcaster_name"),
        "creator_id": text(clip, "creator_id"), "creator_name": text(clip, "creator_name"),
        "game_id": text(clip, "game_id"), "language": text(clip, "language"), "thumbnail_url": text(clip, "thumbnail_url"),
        "duration": count(clip, "duration"), "views": count(clip, "view_count"), "video_id": text(clip, "video_id"),
        "vod_offset": clip.get("vod_offset").cloned().unwrap_or(Value::Null),
        "created_at": iso(&text(clip, "created_at")), "is_featured": clip.get("is_featured") == Some(&json!(true)),
    })
}

fn duration(clip: &Value) -> f64 { clip.get("duration").map_or(0.0, js::to_number) }

/// Up to 300 clips of a broadcaster, newest first as Helix sends them; `range` is `(started_at, ended_at)`.
async fn fetch_clips(client: &TwitchClient, broadcaster_id: &str, range: Option<(String, String)>) -> Result<Vec<Value>> {
    let mut clips = Vec::new();
    let mut cursor = String::new();
    loop {
        let mut query = vec![("broadcaster_id", broadcaster_id), ("first", "100")];
        if let Some((start, end)) = &range { query.push(("started_at", start)); query.push(("ended_at", end)); }
        if !cursor.is_empty() { query.push(("after", &cursor)); }
        let page = client.helix(Method::GET, "clips", &query, None).await?;
        clips.extend(page["data"].as_array().into_iter().flatten().map(to_cached_clip));
        match page["pagination"]["cursor"].as_str().filter(|next| !next.is_empty()) {
            Some(next) if clips.len() < MAX_CLIPS => cursor = next.to_owned(),
            _ => break,
        }
    }
    clips.truncate(MAX_CLIPS);
    Ok(clips)
}

/// Clips are only kept in Redis (what TS did); the file cache is not rewritten every 15 s.
async fn redis_get(key: &str) -> Option<Value> {
    let store = cache::unprefixed_redis()?;
    match store.get(key).await {
        // Written by TS as JSON text: accept text and objects.
        Ok(Some(Value::String(raw))) => serde_json::from_str(&raw).ok(),
        Ok(found) => found,
        Err(error) => { log::warn(&format!("clip cache: failed to read redis: {error}")); None }
    }
}

async fn redis_set(key: &str, value: Value) {
    let Some(store) = cache::unprefixed_redis() else { return };
    if let Err(error) = store.set(key, value).await { log::warn(&format!("clip cache: failed to write redis: {error}")); }
}

// ---- streamer clip cache ------------------------------------------------------------------------

#[derive(Default)]
struct Streamer { initialized: bool, broadcaster_id: String, channel: String, display_name: String, updated_at: i64, clips: Vec<Value> }

static STREAMER: Mutex<Streamer> = Mutex::new(Streamer { initialized: false, broadcaster_id: String::new(), channel: String::new(), display_name: String::new(), updated_at: 0, clips: Vec::new() });
static REFRESHING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn streamer() -> MutexGuard<'static, Streamer> { STREAMER.lock().unwrap_or_else(|e| e.into_inner()) }

pub(super) fn clear_streamer() { *streamer() = Streamer::default(); }

async fn persist() {
    let (key, value) = {
        let streamer = streamer();
        if streamer.broadcaster_id.is_empty() { return; }
        (format!("{STREAMER_CACHE_PREFIX}{}", streamer.broadcaster_id), json!({
            "broadcaster_id": streamer.broadcaster_id, "channel": streamer.channel, "display_name": streamer.display_name,
            "updated_at": streamer.updated_at, "clips": streamer.clips,
        }))
    };
    redis_set(&key, value).await;
}

async fn restore(client: &TwitchClient, id: &str) {
    let key = format!("{STREAMER_CACHE_PREFIX}{id}");
    let Some(saved) = redis_get(&key).await else { return };
    let Some(clips) = saved["clips"].as_array() else { return };
    let mut streamer = streamer();
    if streamer.broadcaster_id != id || !super::is_current(client) { return; }
    streamer.clips = clips.clone();
    streamer.updated_at = saved["updated_at"].as_f64().unwrap_or(0.0) as i64;
    streamer.initialized = true;
    log::regular(&format!("streamer clip cache: restored {} clips from redis", streamer.clips.len()));
}

/// Takes the primary channel from the Twitch client (once, or again with `force`) and restores its
/// cache from Redis. `false` while Twitch is not connected yet.
async fn identify(force: bool) -> bool {
    let Some(client) = super::client() else { return false };
    let Some(channel) = client.primary_channel() else { return false };
    let Some(id) = channel["id"].as_str().filter(|id| !id.is_empty()) else { return false };
    {
        let mut streamer = streamer();
        if !super::is_current(&client) { return false; }
        if streamer.broadcaster_id != id { *streamer = Streamer::default(); }
        else if !force { return true; }
        streamer.broadcaster_id = id.to_owned();
        streamer.channel = text(channel, "login").to_lowercase();
        streamer.display_name = channel.get("display_name").filter(|name| !name.is_null()).or_else(|| channel.get("login")).map(js::to_string).unwrap_or_default();
    }
    restore(&client, id).await;
    true
}

/// TS `initStreamerClipCache` (also on reload): the primary channel's clips, from Redis first, then refreshed.
pub async fn init() {
    if identify(true).await { refresh().await; }
}

/// TS `refreshStreamerClipCache`, one at a time.
pub async fn refresh() {
    let Some(client) = super::client() else { return };
    let id = streamer().broadcaster_id.clone();
    if client.primary_channel_id() != Some(id.as_str()) { return; }
    let Ok(_refresh) = REFRESHING.try_lock() else { return };
    match fetch_clips(&client, &id, None).await {
        Ok(next) => {
            let (created, deleted) = {
                let mut streamer = streamer();
                if streamer.broadcaster_id != id || !super::is_current(&client) { return; }
                let created = next.iter().filter(|clip| !streamer.clips.iter().any(|old| old["id"] == clip["id"])).count();
                let deleted = streamer.clips.iter().filter(|old| !next.iter().any(|clip| clip["id"] == old["id"])).count();
                streamer.clips = next;
                streamer.updated_at = now_ms();
                streamer.initialized = true;
                (created, deleted)
            };
            persist().await;
            let total = streamer().clips.len();
            if created > 0 || deleted > 0 { log::regular(&format!("streamer clip cache updated: {total} clips (+{created}/-{deleted})")); }
            else { log::debug(&format!("streamer clip cache unchanged: {total} clips")); }
        }
        Err(error) => { log::warn("streamer clip cache refresh failed"); log::warn(&format!("{error:#}")); }
    }
}

/// TS `upsertStreamerClip`: a clip that was just created goes to the front of the cache.
pub async fn upsert(clip: &Value) {
    if !clip.get("id").is_some_and(js::truthy) { return; }
    let normalized = to_cached_clip(clip);
    {
        let mut streamer = streamer();
        let foreign = !streamer.broadcaster_id.is_empty() && !text(&normalized, "broadcaster_id").is_empty() && text(&normalized, "broadcaster_id") != streamer.broadcaster_id;
        if foreign { return; }
        streamer.clips.retain(|entry| entry["id"] != normalized["id"]);
        streamer.clips.insert(0, normalized.clone());
        streamer.clips.truncate(MAX_CLIPS);
        streamer.updated_at = now_ms();
        streamer.initialized = true;
    }
    persist().await;
    log::regular(&format!("streamer clip cache: added/updated clip {} ({} cached)", text(&normalized, "id"), streamer().clips.len()));
}

/// The cache when it is ready and `channel` is the streamer's.
fn streamer_pool(channel: &str) -> Option<Pool> {
    let streamer = streamer();
    if !streamer.initialized { return None; }
    if !channel.is_empty() && channel != streamer.channel && channel != streamer.display_name.to_lowercase() { return None; }
    Some(Pool { cached_at: streamer.updated_at, channel: streamer.channel.clone(), display_name: streamer.display_name.clone(), clips: streamer.clips.clone() })
}

/// Refreshes every 15 s (the TS "moderate scheduler"). Twitch connects in the background, so the first
/// refresh waits for it (checking every 2 s) instead of TS's boot-time init.
pub fn start_scheduler() {
    runtime::spawn(async {
        loop {
            let ready = identify(false).await;
            if ready { refresh().await; }
            tokio::time::sleep(if ready { REFRESH_PERIOD } else { Duration::from_secs(2) }).await;
        }
    });
}

// ---- random clips ------------------------------------------------------------------------------

struct Pool { cached_at: i64, channel: String, display_name: String, clips: Vec<Value> }

#[derive(Clone, Debug, Default)]
pub struct Options {
    pub channel: String,
    pub single: bool,
    pub top: bool,
    pub volume: f64,
    pub max_length: f64,
    pub filter_long: bool,
    pub show_info: bool,
    pub show_timer: bool,
    pub recent_days: f64,
    /// Only clips of this Twitch category.
    pub game_id: String,
}

fn normalize_channel(channel: &str) -> String { channel.trim().trim_start_matches('@').to_lowercase() }

/// `Number(value) || fallback`.
fn or(value: f64, fallback: f64) -> f64 { if value.is_nan() || value == 0.0 { fallback } else { value } }

fn normalize(options: Options) -> Options {
    Options {
        channel: normalize_channel(&options.channel),
        volume: or(options.volume, 0.0).clamp(0.0, 100.0),
        max_length: or(options.max_length, 60.0).clamp(5.0, 60.0),
        recent_days: or(options.recent_days, 0.0).max(0.0),
        ..options
    }
}

/// JS `encodeURIComponent`.
fn encode_uri_component(text: &str) -> String {
    const KEEP: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'!').remove(b'~').remove(b'*').remove(b'\'').remove(b'(').remove(b')');
    utf8_percent_encode(text, KEEP).to_string()
}

fn pool_key(channel: &str, days: f64) -> String { format!("{POOL_CACHE_PREFIX}{}:days:{}", encode_uri_component(&normalize_channel(channel)), js::to_string(&js::number(days.max(0.0)))) }

/// The clips of the pool the options allow.
fn eligible(clips: &[Value], options: &Options) -> Vec<Value> {
    clips.iter().filter(|clip| (options.game_id.is_empty() || text(clip, "game_id") == options.game_id) && (!options.filter_long || duration(clip) <= options.max_length)).cloned().collect()
}

/// Seconds a clip is shown: its duration, at least 1 and at most `max_length`.
fn playback_seconds(clip: &Value, max_length: f64) -> f64 { 1f64.max(f64::min(1f64.max(or(duration(clip), 1.0)), max_length)) }

/// Streamer cache first, then the Redis pool (10 minutes), then Twitch.
async fn fetch_pool(client: &TwitchClient, channel: &str, days: f64) -> Result<Pool> {
    let channel = normalize_channel(channel);
    if let Some(mut pool) = streamer_pool(&channel) {
        if days > 0.0 {
            let cutoff = now_ms() as f64 - days * 86_400_000.0;
            pool.clips.retain(|clip| DateTime::parse_from_rfc3339(&text(clip, "created_at")).is_ok_and(|created| created.timestamp_millis() as f64 >= cutoff));
        }
        return Ok(pool);
    }
    let key = pool_key(&channel, days);
    if let Some(saved) = redis_get(&key).await {
        let fresh = saved["cached_at"].as_f64().is_some_and(|at| (now_ms() as f64 - at) <= POOL_TTL_MS as f64);
        if let (true, Some(clips)) = (fresh, saved["clips"].as_array()) {
            log::debug(&format!("random clips: redis cache hit for {channel} ({} clips)", clips.len()));
            return Ok(Pool { cached_at: saved["cached_at"].as_f64().unwrap_or(0.0) as i64, channel: text(&saved, "channel"), display_name: text(&saved, "channel_display_name"), clips: clips.clone() });
        }
    }
    let answer = client.helix(Method::GET, "users", &[("login", &channel)], None).await?;
    let Some(user) = answer["data"].as_array().and_then(|users| users.first()) else { anyhow::bail!("Twitch channel not found: {channel}") };
    let range = (days > 0.0).then(|| {
        let now = Utc::now();
        ((now - chrono::Duration::milliseconds((days * 86_400_000.0) as i64)).to_rfc3339_opts(SecondsFormat::Millis, true), now.to_rfc3339_opts(SecondsFormat::Millis, true))
    });
    let clips = fetch_clips(client, &text(user, "id"), range).await?;
    let name = Some(text(user, "login")).filter(|name| !name.is_empty()).unwrap_or_else(|| channel.clone());
    let display_name = Some(text(user, "display_name")).filter(|name| !name.is_empty()).unwrap_or_else(|| name.clone());
    let pool = Pool { cached_at: now_ms(), channel: name, display_name, clips };
    redis_set(&key, json!({"cached_at": pool.cached_at, "channel": pool.channel, "channel_display_name": pool.display_name, "clips": pool.clips})).await;
    Ok(pool)
}

#[derive(Default)]
struct Player {
    generation: u64,
    active: bool,
    timer: Option<AbortHandle>,
    options: Option<Options>,
    clips: Vec<Value>,
    recent: Vec<String>,
    channel: String,
    display_name: String,
}

static PLAYER: Mutex<Player> = Mutex::new(Player { generation: 0, active: false, timer: None, options: None, clips: Vec::new(), recent: Vec::new(), channel: String::new(), display_name: String::new() });

fn player() -> MutexGuard<'static, Player> { PLAYER.lock().unwrap_or_else(|e| e.into_inner()) }

fn notify(data: Value) { registry::notify("notify_random_clips", data); }

impl Player {
    fn remember(&mut self, id: &str) {
        if id.is_empty() { return; }
        self.recent.retain(|entry| entry != id);
        self.recent.push(id.to_owned());
        if self.recent.len() > RECENT_HISTORY { self.recent.drain(..self.recent.len() - RECENT_HISTORY); }
    }

    /// The first (`top`) or a random clip not played recently; the history restarts when all have been played.
    fn select(&mut self) -> Option<Value> {
        let options = self.options.as_ref()?;
        if self.clips.is_empty() { return None; }
        let mut available: Vec<&Value> = self.clips.iter().filter(|clip| !self.recent.contains(&text(clip, "id"))).collect();
        if available.is_empty() { self.recent.clear(); available = self.clips.iter().collect(); }
        if options.top { return available.first().map(|clip| (*clip).clone()); }
        Some(available[(rand::random::<f64>() * available.len() as f64).floor() as usize % available.len()].clone())
    }

    fn clear_timer(&mut self) { if let Some(timer) = self.timer.take() { timer.abort(); } }
}

/// Sends the clip to the overlay; the seconds it plays.
fn send_clip(clip: &Value, options: &Options) -> f64 {
    let seconds = playback_seconds(clip, options.max_length);
    notify(json!({
        "action": "play",
        "clip": {"id": clip["id"], "title": clip["title"], "media_url": format!("/api/random-clips/media/{}", encode_uri_component(&text(clip, "id"))),
            "duration": clip["duration"], "broadcaster_name": clip["broadcaster_name"], "creator_name": clip["creator_name"], "thumbnail_url": clip["thumbnail_url"]},
        "volume": js::number(options.volume), "info": options.show_info, "show_timer": options.show_timer, "playback_seconds": js::number(seconds),
    }));
    seconds
}

/// After `seconds`: stop (single) or go on with the next clip, unless a newer enable/disable happened.
fn schedule(generation: u64, seconds: f64) {
    let mut state = player();
    state.clear_timer();
    let timer = runtime::spawn(async move {
        tokio::time::sleep(Duration::from_millis((seconds * 1000.0).ceil() as u64)).await;
        let single = {
            let mut state = player();
            if !state.active || state.generation != generation { return; }
            let Some(options) = state.options.as_ref() else { return };
            let single = options.single;
            if single { state.active = false; state.timer = None; }
            single
        };
        if single { notify(json!({"action": "disable", "reason": "finished"})); } else { play_next(generation); }
    });
    state.timer = Some(timer.abort_handle());
}

fn play_next(generation: u64) {
    let (clip, options, name) = {
        let mut state = player();
        if !state.active || state.generation != generation { return; }
        let Some(options) = state.options.clone() else { return };
        let Some(clip) = state.select() else {
            let channel = state.channel.clone();
            drop(state);
            log::warn(&format!("random clips: no eligible clips for {channel}"));
            disable(true);
            return;
        };
        state.remember(&text(&clip, "id"));
        (clip, options, state.display_name.clone())
    };
    let seconds = send_clip(&clip, &options);
    log::regular(&format!("random clips: play {} ({}s) from {name}", text(&clip, "id"), js::to_string(&js::number(seconds))));
    schedule(generation, seconds);
}

/// TS `disableRandomClips`.
pub fn disable(announce: bool) {
    {
        let mut state = player();
        state.generation += 1;
        state.active = false;
        state.clear_timer();
        *state = Player { generation: state.generation, ..Player::default() };
    }
    if announce { notify(json!({"action": "disable"})); }
}

/// Starts playing `pool` for the enable call of `generation`; the first clip, or `None` when nothing is eligible.
fn start(generation: u64, options: Options, pool: Pool) -> Option<Value> {
    let clips = eligible(&pool.clips, &options);
    if clips.is_empty() {
        log::warn(&format!("random clips: no eligible clips found for {}{}", pool.display_name, if options.game_id.is_empty() { String::new() } else { format!(" in category {}", options.game_id) }));
        notify(json!({"action": "disable", "reason": "no_clips"}));
        return None;
    }
    let first = {
        let mut state = player();
        state.active = true;
        state.options = Some(options.clone());
        state.clips = clips;
        state.recent.clear();
        state.channel = pool.channel;
        state.display_name = pool.display_name;
        let first = state.select()?;
        state.remember(&text(&first, "id"));
        first
    };
    let seconds = send_clip(&first, &options);
    schedule(generation, seconds);
    Some(first)
}

/// TS `enableRandomClips`: the first clip, or `None` when there is nothing to play (or a newer call took over).
pub async fn enable(client: &TwitchClient, options: Options) -> Result<Option<Value>> {
    disable(false);
    let generation = { let mut state = player(); state.generation += 1; state.generation };
    let options = normalize(options);
    let pool = fetch_pool(client, &options.channel, options.recent_days).await?;
    if player().generation != generation { return Ok(None); }
    Ok(start(generation, options, pool))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clip(id: &str, game: &str, seconds: f64) -> Value { json!({"id": id, "game_id": game, "duration": seconds, "title": format!("t{id}"), "broadcaster_name": "Streamer"}) }

    fn options() -> Options { Options { channel: "streamer".into(), volume: 50.0, max_length: 30.0, ..Options::default() } }

    fn pool(clips: Vec<Value>) -> Pool { Pool { cached_at: 0, channel: "streamer".into(), display_name: "Streamer".into(), clips } }

    #[test]
    fn helix_clips_are_mapped_like_twurple_did() {
        let clip = to_cached_clip(&json!({"id": "A", "url": "u", "embed_url": "e", "broadcaster_id": "1", "broadcaster_name": "B", "creator_id": "2", "creator_name": "C", "video_id": "", "game_id": "9",
            "language": "en", "title": "T", "view_count": 7, "created_at": "2024-05-06T07:08:09Z", "thumbnail_url": "th", "duration": 12.5, "vod_offset": null}));
        assert_eq!((clip["views"].clone(), clip["created_at"].clone(), clip["vod_offset"].clone(), clip["is_featured"].clone(), clip["duration"].clone()), (json!(7), json!("2024-05-06T07:08:09.000Z"), Value::Null, json!(false), json!(12.5)));
        assert_eq!(clip.as_object().unwrap().keys().next().unwrap(), "id");
        assert_eq!(iso("garbage"), "garbage");
    }

    #[test]
    fn keys_options_and_eligibility() {
        assert_eq!(pool_key(" @Some Name ", 7.0), "streambot:random-clips:some%20name:days:7");
        assert_eq!(pool_key("a(b)*!", -3.0), "streambot:random-clips:a(b)*!:days:0");
        assert_eq!(encode_uri_component("a/b?c=d&é"), "a%2Fb%3Fc%3Dd%26%C3%A9");
        let normalized = normalize(Options { volume: 500.0, max_length: 0.0, recent_days: -2.0, channel: " @X ".into(), ..Options::default() });
        assert_eq!((normalized.channel.as_str(), normalized.volume, normalized.max_length, normalized.recent_days), ("x", 100.0, 60.0, 0.0));
        assert_eq!(normalize(Options { max_length: 2.0, ..Options::default() }).max_length, 5.0);
        let clips = [clip("a", "1", 10.0), clip("b", "2", 50.0), clip("c", "1", 50.0)];
        assert_eq!(eligible(&clips, &Options { game_id: "1".into(), ..options() }).len(), 2);
        assert_eq!(eligible(&clips, &Options { filter_long: true, ..options() }).iter().map(|c| text(c, "id")).collect::<Vec<_>>(), ["a"]);
        assert_eq!((playback_seconds(&clip("x", "", 0.0), 30.0), playback_seconds(&clip("x", "", 90.0), 30.0), playback_seconds(&clip("x", "", 12.0), 30.0)), (1.0, 30.0, 12.0));
    }

    #[test]
    fn the_history_avoids_repeats_and_restarts() {
        let mut state = Player { options: Some(Options { top: true, ..options() }), clips: vec![clip("a", "", 5.0), clip("b", "", 5.0)], ..Player::default() };
        assert_eq!(text(&state.select().unwrap(), "id"), "a");
        state.remember("a");
        assert_eq!(text(&state.select().unwrap(), "id"), "b");
        state.remember("b");
        assert_eq!(text(&state.select().unwrap(), "id"), "a", "all played: start again");
        assert!(state.recent.is_empty());
        for index in 0..15 { state.remember(&format!("c{index}")); }
        assert_eq!((state.recent.len(), state.recent[0].as_str()), (10, "c5"));
    }

    fn sent(updates: &mut tokio::sync::broadcast::Receiver<registry::Update>) -> Vec<Value> {
        let mut found = Vec::new();
        while let Ok(update) = updates.try_recv() { if update.method == "notify_random_clips" { found.push(update.data); } }
        found
    }

    #[tokio::test]
    async fn clips_rotate_until_disabled() {
        let _serial = crate::config::integrations::TEST_SERIAL.lock().await;
        disable(false);
        let mut updates = registry::get().subscribe();
        let first = start(77, options(), pool(vec![clip("a", "", 1.0), clip("b", "", 1.0)])).unwrap();
        player().generation = 77;
        let messages = sent(&mut updates);
        assert_eq!(messages[0]["action"], "play");
        assert_eq!((messages[0]["clip"]["media_url"].clone(), messages[0]["volume"].clone(), messages[0]["info"].clone(), messages[0]["playback_seconds"].clone()), (json!(format!("/api/random-clips/media/{}", text(&first, "id"))), json!(50), json!(false), first_seconds(&first)));
        tokio::time::sleep(Duration::from_millis(1_150)).await;
        let next = sent(&mut updates);
        assert_eq!(next.len() >= 1 && next[0]["action"] == "play", true);
        assert_ne!(next[0]["clip"]["id"], messages[0]["clip"]["id"], "the other clip follows");
        disable(true);
        assert_eq!(sent(&mut updates), [json!({"action": "disable"})]);
        tokio::time::sleep(Duration::from_millis(1_300)).await;
        assert!(sent(&mut updates).is_empty(), "a disabled player stays quiet");
    }

    fn first_seconds(clip: &Value) -> Value { js::number(playback_seconds(clip, 30.0)) }

    #[tokio::test]
    async fn single_mode_finishes_and_empty_pools_say_so() {
        let _serial = crate::config::integrations::TEST_SERIAL.lock().await;
        disable(false);
        let mut updates = registry::get().subscribe();
        assert!(start(5, Options { game_id: "x".into(), ..options() }, pool(vec![clip("a", "1", 5.0)])).is_none());
        assert_eq!(sent(&mut updates), [json!({"action": "disable", "reason": "no_clips"})]);
        start(6, Options { single: true, ..options() }, pool(vec![clip("a", "", 1.2)]));
        player().generation = 6;
        assert_eq!(sent(&mut updates).len(), 1);
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        assert!(sent(&mut updates).is_empty(), "1.2 s have not passed");
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(sent(&mut updates), [json!({"action": "disable", "reason": "finished"})]);
        assert!(!player().active);
    }
}
