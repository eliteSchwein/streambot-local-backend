//! The music player (TS MusicHelper): mpv plays the files of the music folder (or the downloaded song
//! requests) through the Streambot `music` sink, steered over its IPC socket. This module keeps the state,
//! publishes `notify_music_update` / `notify_playlist_update` and remembers what played for a restart.
//! Every runtime file lives in `runtime_dir()` (`/tmp`, or `STREAMBOT_RUNTIME_DIR`), never below the config.
pub mod api;
pub mod macro_task;
pub mod mpv;
pub mod song_request;
pub mod tools;

use crate::{audio, config, internal::{log, runtime}, macros::js, server::registry};
use serde_json::{json, Map, Value};
use std::{collections::HashMap, path::{Path, PathBuf}, sync::{atomic::{AtomicU64, Ordering}, LazyLock, Mutex, MutexGuard}, time::{Duration, Instant, SystemTime}};
use tokio::task::AbortHandle;

pub(crate) const SOCKET: &str = "streambot-music-mpv.sock";
const STATE_FILE: &str = "streambot-music-state.json";
const THUMBNAIL_FILE: &str = "streambot-music-thumbnail.png";
pub(crate) const SONG_REQUEST_DIR: &str = "songrequests";
const MUSIC_CONFIG_NAME: &str = "music";
const DEFAULT_MUSIC_PATH: &str = "$HOME/Music/Streambot";
const UPDATE_INTERVAL: Duration = Duration::from_secs(1);
/// Volume can also change outside (pavucontrol, presets): the tick re-reads it, just not every tick.
const VOLUME_REFRESH: Duration = Duration::from_secs(5);
/// Progress changes every tick; the rest only on real changes: written at once, or every 10 s for progress alone.
const STATE_PROGRESS_WRITE: Duration = Duration::from_secs(10);
const MUSIC_EXTENSIONS: [&str; 6] = ["mp3", "flac", "wav", "ogg", "m4a", "opus"];

// --- runtime files --------------------------------------------------------------------------------------------

#[cfg(test)]
static TEST_RUNTIME: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Where the socket, the crash state, the thumbnail and the song-request downloads live.
pub fn runtime_dir() -> PathBuf {
    #[cfg(test)]
    if let Some(dir) = TEST_RUNTIME.lock().unwrap_or_else(|e| e.into_inner()).clone() { return dir; }
    std::env::var_os("STREAMBOT_RUNTIME_DIR").map(PathBuf::from).filter(|dir| !dir.as_os_str().is_empty()).unwrap_or_else(|| PathBuf::from("/tmp"))
}

pub(crate) fn runtime_path(name: &str) -> PathBuf { runtime_dir().join(name) }
pub fn song_request_path() -> PathBuf { runtime_path(SONG_REQUEST_DIR) }
fn state_path() -> PathBuf { runtime_path(STATE_FILE) }
fn thumbnail_path() -> PathBuf { runtime_path(THUMBNAIL_FILE) }

// --- state ---------------------------------------------------------------------------------------------------------

pub(crate) struct State {
    pub music_path: PathBuf,
    pub song_request_enabled: bool,
    pub mpris_enabled: bool,
    pub mpris_script: String,
    pub overlay_duration: Duration,
    /// The last published `notify_music_update` (`Null` before the first one).
    pub status: Value,
    pub requests: song_request::Requests,
    pub pending_crash: Option<Value>,
    pub suppress_state_write: bool,
    pub overlay_timer: Option<AbortHandle>,
    pub update_task: Option<AbortHandle>,
    thumbnail_key: Option<String>,
    thumbnail: Value,
    pub shuffle: bool,
    pub last_pos: Option<i64>,
    pub suppress_navigation: bool,
    pub playlist_payload: Value,
    cached_volume: Option<(f64, Instant)>,
    file_counts: HashMap<PathBuf, (SystemTime, usize)>,
    last_state_signature: Option<String>,
    last_state_write: Option<Instant>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            music_path: expand_path(DEFAULT_MUSIC_PATH), song_request_enabled: false, mpris_enabled: true, mpris_script: String::new(), overlay_duration: Duration::from_millis(15_000),
            status: Value::Null, requests: song_request::Requests::default(), pending_crash: None, suppress_state_write: true, overlay_timer: None, update_task: None,
            thumbnail_key: None, thumbnail: Value::Null, shuffle: false, last_pos: None, suppress_navigation: true,
            playlist_payload: json!({"files": [], "playlist_length": 0, "current_index": -1, "window_start": 0, "window_end": -1}),
            cached_volume: None, file_counts: HashMap::new(), last_state_signature: None, last_state_write: None,
        }
    }
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));

/// Short, synchronous access only; never held across an await.
pub(crate) fn state() -> MutexGuard<'static, State> { STATE.lock().unwrap_or_else(|e| e.into_inner()) }

fn home() -> PathBuf { std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(".")) }

/// TS `expandPath`: `$HOME` (first occurrence) and a leading `~`.
pub fn expand_path(input: &str) -> PathBuf {
    let home = home().to_string_lossy().into_owned();
    let expanded = input.replacen("$HOME", &home, 1);
    PathBuf::from(match expanded.strip_prefix('~') { Some(rest) => format!("{home}{rest}"), None => expanded })
}

/// TS `parseBooleanValue`.
pub fn parse_boolean(value: &Value, fallback: bool) -> bool {
    match value {
        Value::Null => fallback,
        Value::String(text) if text.is_empty() => fallback,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        other => match js::to_string(other).trim().to_lowercase().as_str() {
            "true" | "1" | "yes" | "on" | "enabled" | "enable" => true,
            "false" | "0" | "no" | "off" | "disabled" | "disable" => false,
            _ => fallback,
        },
    }
}

pub fn is_music_file(filename: &str) -> bool {
    Path::new(filename).extension().is_some_and(|extension| MUSIC_EXTENSIONS.contains(&extension.to_string_lossy().to_lowercase().as_str()))
}

fn file_name(path: &str) -> String { Path::new(path).file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default() }

/// `path.resolve` without the disk: absolute and cleaned.
fn resolve(path: &str) -> PathBuf {
    let absolute = if path.starts_with('/') { PathBuf::from(path) } else { std::env::current_dir().unwrap_or_default().join(path) };
    let mut clean = PathBuf::new();
    for part in absolute.components() {
        match part { std::path::Component::ParentDir => { clean.pop(); } std::path::Component::CurDir => {} other => clean.push(other) }
    }
    clean
}

fn same_path(a: &str, b: &str) -> bool { a == b || resolve(a) == resolve(b) }

// --- configuration -----------------------------------------------------------------------------------------------

/// The `[music]` section of the `.env` with its values typed like js-conf-parser.
fn music_config() -> Map<String, Value> {
    let mut merged: Map<String, Value> = [("path".to_owned(), json!(DEFAULT_MUSIC_PATH)), ("songrequest".to_owned(), json!(false)), ("overlay_duration".to_owned(), json!(15_000))].into_iter().collect();
    if let Some(section) = config::try_get().and_then(|config| config.section(MUSIC_CONFIG_NAME)) {
        for (key, raw) in section { merged.insert(key.clone(), config::value::parse(raw)); }
    }
    merged
}

/// The first of `keys` that is set (`a ?? b ?? ...`).
fn first<'a>(map: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> { keys.iter().find_map(|key| map.get(*key).filter(|value| !value.is_null())) }

pub(crate) fn apply_config(music: &Map<String, Value>) {
    let mut state = state();
    let duration = js::to_number(music.get("overlay_duration").unwrap_or(&Value::Null));
    state.overlay_duration = Duration::from_millis(if duration.is_finite() && duration >= 0.0 { duration as u64 } else { 15_000 });
    state.music_path = expand_path(&js::to_string(music.get("path").unwrap_or(&json!(DEFAULT_MUSIC_PATH))));
    state.song_request_enabled = matches!(music.get("songrequest"), Some(Value::Bool(true))) || music.get("songrequest") == Some(&json!("true"));
    state.mpris_enabled = parse_boolean(first(music, &["mpris", "mpris_enabled", "mprisEnabled", "playerctl", "playerctl_enabled", "playerctlEnabled"]).unwrap_or(&json!(true)), true);
    state.mpris_script = first(music, &["mpris_script", "mprisScript", "playerctl_script", "playerctlScript"]).map(|value| js::to_string(value).trim().to_owned()).unwrap_or_default();
}

/// TS `loadMusicConfig`.
pub fn load_config() {
    log::regular("init musicplayer");
    apply_config(&music_config());
    let _ = std::fs::create_dir_all(song_request_path());
}

pub fn regular_path() -> PathBuf { state().music_path.clone() }
pub fn is_song_request_enabled() -> bool { state().song_request_enabled }

/// TS `getActiveMusicPath`.
pub fn active_music_path() -> PathBuf { if is_song_request_enabled() { song_request_path() } else { regular_path() } }

fn mpris_args(mpris_enabled: bool, script: &str, existing: &dyn Fn(&Path) -> bool) -> Vec<String> {
    if !mpris_enabled { return Vec::new(); }
    if !script.is_empty() {
        let configured = expand_path(script);
        if !existing(&configured) { log::warn(&format!("mpris enabled but configured mpv-mpris script was not found: {}", configured.display())); return Vec::new(); }
        log::regular(&format!("mpris enabled with configured mpv-mpris script: {}", configured.display()));
        return vec![format!("--script={}", configured.display())];
    }
    let auto_loaded = [PathBuf::from("/etc/mpv/scripts/mpris.so"), home().join(".config/mpv/scripts/mpris.so")];
    if let Some(found) = auto_loaded.iter().find(|file| existing(file)) { log::regular(&format!("mpris enabled with auto-loaded mpv-mpris script: {}", found.display())); return Vec::new(); }
    if let Some(found) = ["/usr/lib/mpv-mpris/mpris.so", "/usr/lib64/mpv-mpris/mpris.so", "/usr/local/lib/mpv-mpris/mpris.so"].iter().map(PathBuf::from).find(|file| existing(file)) {
        log::regular(&format!("mpris enabled with mpv-mpris script: {}", found.display()));
        return vec![format!("--script={}", found.display())];
    }
    log::warn("mpris enabled but mpv-mpris was not found. Install mpv-mpris or set music.mpris_script to the full mpris.so path.");
    Vec::new()
}

/// TS `getInitialMusicVolumePercent`.
fn initial_volume_percent(audio_music: &Value) -> i64 {
    if audio_music.is_null() { return 20; }
    if js::truthy(&audio_music["muted"]) { return 0; }
    let volume = ["current_volume", "default_volume"].iter().find_map(|key| audio_music.get(*key).filter(|v| !v.is_null())).map_or(0.2, js::to_number);
    if !volume.is_finite() { return 20; }
    (volume.clamp(0.0, 1.0) * 100.0).round() as i64
}

// --- files ---------------------------------------------------------------------------------------------------------

/// TS `getRegularMusicFiles`: `[{filename, path}]`, in directory order.
pub fn regular_music_files() -> Vec<Value> {
    let directory = regular_path();
    let Ok(entries) = std::fs::read_dir(&directory) else { return Vec::new() };
    entries.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).filter(|name| is_music_file(name))
        .map(|name| json!({"filename": name, "path": directory.join(&name).to_string_lossy()})).collect()
}

/// A directory's mtime changes whenever an entry comes or goes, so one stat replaces a read per tick.
fn cached_file_count(directory: &Path, count: impl FnOnce() -> usize) -> usize {
    let Ok(modified) = std::fs::metadata(directory).and_then(|meta| meta.modified()) else { state().file_counts.remove(directory); return 0 };
    if let Some((cached, value)) = state().file_counts.get(directory) { if *cached == modified { return *value; } }
    let value = count();
    state().file_counts.insert(directory.to_path_buf(), (modified, value));
    value
}

// --- reading mpv ----------------------------------------------------------------------------------------------------

fn seconds_to_ms(value: &Value) -> i64 {
    let seconds = js::to_number(value);
    if seconds.is_finite() { (seconds * 1000.0).round() as i64 } else { 0 }
}

/// `a ?? b ?? ...` over JSON values, as text.
fn coalesce(values: &[&Value]) -> Value { values.iter().find(|value| !value.is_null()).map_or(Value::Null, |value| (*value).clone()) }

async fn current_music() -> Value {
    let metadata = { let value = mpv::get_property("metadata").await; if value.is_object() { value } else { json!({}) } };
    let duration = seconds_to_ms(&mpv::get_property("duration").await);
    let position = seconds_to_ms(&mpv::get_property("time-pos").await);
    let filename = mpv::get_property("filename").await;
    let media_title = mpv::get_property("media-title").await;
    let text = |value: Value| if value.is_null() { json!("") } else { value };
    let title = coalesce(&[&metadata["title"], &metadata["TITLE"], &media_title, &filename, &json!("")]);
    json!({
        "title": title,
        "artist": text(coalesce(&[&metadata["artist"], &metadata["ARTIST"], &metadata["album_artist"], &metadata["ALBUMARTIST"]])),
        "album": text(coalesce(&[&metadata["album"], &metadata["ALBUM"]])),
        "album_artist": text(coalesce(&[&metadata["album_artist"], &metadata["ALBUMARTIST"]])),
        "duration": duration, "position": position, "progress": position,
        "path": mpv::get_property("path").await, "filename": filename, "pause": mpv::get_property("pause").await,
        "track_number": text(coalesce(&[&metadata["track"], &metadata["TRACK"], &metadata["tracknumber"], &metadata["TRACKNUMBER"]])),
    })
}

/// TS `getMusicVolume`: percent of the music sink (20 when unknown), re-read when forced or stale.
async fn music_volume(force: bool) -> Value {
    let cached = state().cached_volume;
    if !force { if let Some((volume, _)) = cached.filter(|(_, at)| at.elapsed() < VOLUME_REFRESH) { return js::number(volume); } }
    let volume = sink_volume_percent().await;
    state().cached_volume = Some((volume, Instant::now()));
    js::number(volume)
}

/// TS `getPipewireSinkOutputVolumePercent`.
pub async fn sink_volume_percent() -> f64 {
    match audio::sink::output_volume(MUSIC_CONFIG_NAME).await { None => 20.0, Some(volume) => (volume.clamp(0.0, 1.0) * 100.0).round() }
}

async fn music_update(refresh_volume: bool) -> Value {
    let current = current_music().await;
    let volume = music_volume(refresh_volume).await;
    let thumbnail = thumbnail_update(current["path"].as_str()).await;
    let shuffle = state().shuffle;
    let loop_playlist = mpv::get_property("loop-playlist").await;
    let loop_file = mpv::get_property("loop-file").await;
    let is_inf = |value: &Value| *value == json!("inf") || *value == json!(true);
    let (song_requests, music_path, request_path) = { let state = state(); (state.song_request_enabled, state.music_path.clone(), song_request_path()) };
    let playlist_length = if song_requests { cached_file_count(&request_path, || song_request::files().iter().filter(|file| is_music_file(file)).count()) } else { cached_file_count(&music_path, || regular_music_files().len()) };
    let (progress, duration) = (current["progress"].as_f64().unwrap_or(0.0), current["duration"].as_f64().unwrap_or(0.0));
    json!({
        "status": if current["pause"] == json!(true) || js::truthy(&current["pause"]) { "paused" } else { "playing" },
        "path": active_music_path().to_string_lossy(), "volume": volume, "shuffle": shuffle,
        "loop": is_inf(&loop_playlist), "loop_playlist": loop_playlist, "loop_file": is_inf(&loop_file), "loop_file_mode": loop_file,
        "progress": current["progress"], "progress_percentage": js::number(if duration > 0.0 { progress / duration * 100.0 } else { 0.0 }),
        "position": current["position"], "duration": current["duration"], "title": current["title"], "artist": current["artist"], "album": current["album"],
        "thumbnail": thumbnail, "track": current, "playlist_length": playlist_length, "songrequest": song_request::state_value(),
    })
}

// --- thumbnail ------------------------------------------------------------------------------------------------------

fn thumbnail_track_key(track: &str) -> String {
    match std::fs::metadata(track) {
        Ok(meta) => format!("{track}:{}:{}", meta.len(), meta.modified().ok().and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok()).map_or(0.0, |time| time.as_secs_f64() * 1000.0)),
        Err(_) => track.to_owned(),
    }
}

async fn extract_thumbnail(track: &str) -> bool {
    let target = thumbnail_path();
    let args = ["-y", "-hide_banner", "-loglevel", "error", "-i", track, "-map", "0:v:0", "-frames:v", "1", &target.to_string_lossy()];
    if tools::run("ffmpeg", &args).await.is_err() { return false; }
    std::fs::metadata(&target).is_ok_and(|meta| meta.len() > 0)
}

/// TS `getMusicThumbnailUpdate`: the cover of the current track as PNG (extracted once per track).
async fn thumbnail_update(track: Option<&str>) -> Value {
    let target = thumbnail_path();
    let Some(track) = track.filter(|track| Path::new(track).exists()) else {
        let mut state = state();
        state.thumbnail_key = None;
        state.thumbnail = Value::Null;
        drop(state);
        let _ = std::fs::remove_file(&target);
        return Value::Null;
    };
    let key = thumbnail_track_key(track);
    { let state = state(); if state.thumbnail_key.as_ref() == Some(&key) { return state.thumbnail.clone(); } }
    state().thumbnail_key = Some(key);
    let _ = std::fs::remove_file(&target);
    let payload = if extract_thumbnail(track).await && target.exists() {
        use base64::Engine;
        let encoded = base64::engine::general_purpose::STANDARD.encode(std::fs::read(&target).unwrap_or_default());
        json!({"path": target.to_string_lossy(), "mime": "image/png", "base64": encoded, "data_url": format!("data:image/png;base64,{encoded}")})
    } else { Value::Null };
    state().thumbnail = payload.clone();
    payload
}

// --- status and sync --------------------------------------------------------------------------------------------------

pub fn status() -> Value { state().status.clone() }

/// TS `getSongCmd`: `artist - title`.
pub fn song_text() -> String {
    let status = status();
    if status.is_null() { return String::new(); }
    let title = if status["title"].is_null() { String::new() } else { js::to_string(&status["title"]) };
    if js::truthy(&status["artist"]) { format!("{} - {title}", js::to_string(&status["artist"])) } else { title }
}

static SYNC_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static SYNC_REQUESTED: AtomicU64 = AtomicU64::new(0);
static SYNC_COVERED: AtomicU64 = AtomicU64::new(0);

async fn run_sync(refresh_volume: bool) {
    let status = music_update(refresh_volume).await;
    state().status = status.clone();
    write_crash_state(&status);
    registry::notify("notify_music_update", status);
}

/// TS `sync`: always reflects the state after the caller's command. While one runs, the callers that arrive
/// share one follow-up run.
pub async fn sync() {
    let ticket = SYNC_REQUESTED.fetch_add(1, Ordering::SeqCst) + 1;
    let _running = SYNC_LOCK.lock().await;
    if SYNC_COVERED.load(Ordering::SeqCst) >= ticket { return; }
    let started = SYNC_REQUESTED.load(Ordering::SeqCst);
    run_sync(true).await;
    SYNC_COVERED.store(started, Ordering::SeqCst);
}

/// The periodic tick: skipped while a sync runs, so slow ticks on a Pi cannot pile up.
async fn sync_tick() {
    let Ok(_running) = SYNC_LOCK.try_lock() else { return };
    run_sync(false).await;
}

fn start_update_interval() {
    stop_update_interval();
    let task = runtime::spawn(async { loop { tokio::time::sleep(UPDATE_INTERVAL).await; sync_tick().await; } });
    state().update_task = Some(task.abort_handle());
}

fn stop_update_interval() { if let Some(task) = state().update_task.take() { task.abort(); } }

// --- the playlist -------------------------------------------------------------------------------------------------------

/// TS `getPlaylist`: mpv's playlist without the folder entry itself.
pub async fn playlist() -> Vec<Value> {
    let Value::Array(items) = mpv::get_property("playlist").await else { return Vec::new() };
    let active = active_music_path().to_string_lossy().into_owned();
    items.into_iter().filter(|item| { let file = playlist_item_path(item); !file.is_empty() && !same_path(&file, &active) }).collect()
}

pub(crate) fn playlist_item_path(item: &Value) -> String { coalesce(&[&item["filename"], &item["path"]]).as_str().unwrap_or_default().to_owned() }

async fn playlist_pos() -> Option<i64> {
    let value = mpv::get_property("playlist-pos").await;
    let parsed = js::to_number(&value);
    parsed.is_finite().then_some(parsed as i64)
}

pub fn playlist_update_payload() -> Value { state().playlist_payload.clone() }

/// TS `notifyPlaylistUpdate`: a window of 21 entries around the current one.
pub async fn notify_playlist_update() {
    let playlist = playlist().await;
    let length = playlist.len() as i64;
    let current = playlist_pos().await.map_or(-1, |raw| raw.min(length - 1).max(0));
    let (start, end) = if current >= 0 { ((current - 10).max(0), length.min(current + 11)) } else { (0, length.min(21)) };
    let payload = json!({"files": &playlist[start as usize..end as usize], "playlist_length": length, "current_index": current, "window_start": start, "window_end": (start - 1).max(end - 1)});
    state().playlist_payload = payload.clone();
    registry::notify("notify_playlist_update", payload);
}

// --- the crash state ------------------------------------------------------------------------------------------------------

/// TS `readMusicCrashState`.
fn read_crash_state() -> Option<Value> {
    let text = std::fs::read_to_string(state_path()).ok()?;
    match serde_json::from_str(&text) { Ok(state) => Some(state), Err(error) => { log::warn(&format!("failed to read music crash state: {error}")); None } }
}

/// What the next start restores: the playing track, its position and the song-request queue.
fn crash_state_of(status: &Value, state: &State) -> Value {
    let track = &status["track"];
    let track_path = coalesce(&[&track["path"]]);
    let filename = if !track["filename"].is_null() { track["filename"].clone() } else { track_path.as_str().map_or(Value::Null, |path| json!(file_name(path))) };
    let text = |first: &Value, second: &Value| { let value = coalesce(&[first, second]); if value.is_null() { json!("") } else { value } };
    let number = |first: &Value, second: &Value| { let value = js::to_number(&coalesce(&[first, second, &json!(0)])); if value.is_finite() { js::number(value) } else { Value::Null } };
    let requests = &state.requests;
    json!({
        "path": track_path, "filename": filename, "title": text(&status["title"], &track["title"]), "artist": text(&status["artist"], &track["artist"]),
        "progress": number(&status["progress"], &track["progress"]), "duration": number(&status["duration"], &track["duration"]),
        "paused": status["status"] == "paused" || track["pause"] == json!(true),
        "songrequest_enabled": state.song_request_enabled, "songrequest_active": state.song_request_enabled,
        "current_is_songrequest": track_path.as_str().is_some_and(|path| path.starts_with(&*song_request_path().to_string_lossy())),
        "songrequest_queue": requests.queue, "songrequest_title_map": requests.titles, "songrequest_requester_map": requests.requesters,
        "songrequest_added_at_map": requests.added_at, "songrequest_query_map": requests.queries, "songrequest_blocklist": requests.blocklist,
        "songrequest_current_index": requests.current_index, "songrequest_current_url": status["songrequest"]["current_url"].clone(),
        "updated_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    })
}

fn write_crash_state(status: &Value) {
    let (document, signature) = {
        let mut state = state();
        if state.suppress_state_write { return; }
        let document = crash_state_of(status, &state);
        let mut stable = document.clone();
        if let Some(map) = stable.as_object_mut() { map.shift_remove("progress"); map.shift_remove("updated_at"); }
        let signature = stable.to_string();
        if state.last_state_signature.as_ref() == Some(&signature) && state.last_state_write.is_some_and(|at| at.elapsed() < STATE_PROGRESS_WRITE) { return; }
        (document, signature)
    };
    let target = state_path();
    let temporary = PathBuf::from(format!("{}.tmp", target.display()));
    let written = serde_json::to_string_pretty(&document).map_err(|error| error.to_string())
        .and_then(|text| std::fs::write(&temporary, text).map_err(|error| error.to_string()))
        .and_then(|()| std::fs::rename(&temporary, &target).map_err(|error| error.to_string()));
    match written {
        Ok(()) => { let mut state = state(); state.last_state_signature = Some(signature); state.last_state_write = Some(Instant::now()); }
        Err(error) => log::warn(&format!("failed to write music crash state: {error}")),
    }
}

/// TS `applyMusicCrashState`: back to the track and position of the last run.
async fn apply_crash_state() {
    let saved = state().pending_crash.take().or_else(read_crash_state);
    let Some(saved) = saved else { return };
    let (wanted_path, wanted_filename) = (saved["path"].as_str().filter(|p| !p.is_empty()).map(str::to_owned), saved["filename"].as_str().filter(|p| !p.is_empty()).map(str::to_owned));
    if wanted_path.is_none() && wanted_filename.is_none() { return; }
    if !mpv::is_ready() { return; }
    log::regular("apply music crash state");

    let index = playlist().await.iter().position(|item| {
        let item_path = playlist_item_path(item);
        wanted_path.as_ref().is_some_and(|wanted| same_path(&item_path, wanted)) || wanted_filename.as_ref().is_some_and(|name| file_name(&item_path) == *name)
    });
    match (index, &wanted_path) {
        (Some(index), _) => { mpv::command(vec![json!("set_property"), json!("playlist-pos"), json!(index)]).await; }
        (None, Some(path)) if Path::new(path).exists() => { mpv::command(vec![json!("loadfile"), json!(path), json!("replace")]).await; }
        _ => { log::warn("music crash recovery skipped: previous song not found"); return; }
    }
    sleep(300).await;
    let progress = js::to_number(&saved["progress"]);
    if progress > 0.0 { mpv::command(vec![json!("seek"), js::number(progress / 1000.0), json!("absolute")]).await; }
    mpv::command(vec![json!("set_property"), json!("pause"), json!(saved["paused"] == json!(true))]).await;
    log::regular(&format!("music crash state restored: {}", if saved["filename"].is_null() { js::to_string(&saved["path"]) } else { js::to_string(&saved["filename"]) }));
}

async fn sleep(milliseconds: u64) { tokio::time::sleep(Duration::from_millis(milliseconds)).await; }

// --- start and stop --------------------------------------------------------------------------------------------------------

async fn wait_for_socket() { for _ in 0..50 { if mpv::socket_path().exists() { return; } sleep(100).await; } }

/// What is published when the player is not (or no longer) running.
async fn publish_idle_state() {
    state().suppress_state_write = false;
    notify_playlist_update().await;
    song_request::notify_update();
    sync().await;
}

/// TS `startMusicPlayer`.
pub async fn start_player(restore_mode_from_state: bool) {
    let saved = read_crash_state();
    // The queue is restored at once: the cloud connects earlier than the player and must see it.
    state().pending_crash = saved.clone();
    song_request::restore_runtime(saved.as_ref(), restore_mode_from_state);
    state().suppress_state_write = true;
    stop_player().await;

    if !tools::available("mpv").await {
        log::warn("music player not started: mpv is not installed or not available in PATH");
        publish_idle_state().await;
        return;
    }
    let song_requests = is_song_request_enabled();
    if song_requests { let _ = std::fs::create_dir_all(song_request_path()); }
    let files: Vec<String> = if song_requests { song_request::files().into_iter().filter(|file| is_music_file(file)).collect() } else { regular_music_files().iter().filter_map(|file| file["path"].as_str().map(str::to_owned)).collect() };
    if files.is_empty() {
        log::warn("music player not started: no music files found");
        publish_idle_state().await;
        return;
    }
    let _ = std::fs::remove_file(mpv::socket_path());

    let initial_volume = initial_volume_percent(&audio::data()[MUSIC_CONFIG_NAME]);
    let (mpris, script) = { let state = state(); (state.mpris_enabled, state.mpris_script.clone()) };
    let mut args: Vec<String> = ["--loop-playlist=inf", "--no-video", "--idle=yes", "--volume=100", "--audio-client-name=streambot_music"].iter().map(|arg| (*arg).to_owned()).collect();
    args.push(format!("--audio-device=pulse/{}", audio::pulse::streambot_sink_name(MUSIC_CONFIG_NAME)));
    args.push(format!("--input-ipc-server={}", mpv::socket_path().display()));
    args.extend(mpris_args(mpris, &script, &|path| path.exists()));
    args.extend(files);

    let started = mpv::start(args, || {
        mpv::stop_event_listener();
        reset_navigation();
        stop_update_interval();
        // Publish the stopped state once; there is no periodic sync.
        runtime::spawn(async { sync().await });
    }).await;
    if let Err(error) = started { log::error(&format!("[mpv] failed to start: {error}")); publish_idle_state().await; return; }
    audio::sink::set_output_volume(MUSIC_CONFIG_NAME, initial_volume as f64 / 100.0).await;

    wait_for_socket().await;
    if !mpv::socket_path().exists() {
        log::warn("music player not ready: mpv socket missing");
        mpv::kill();
        state().suppress_state_write = false;
        song_request::notify_update();
        sync().await;
        return;
    }

    start_event_listener();
    if state().shuffle { mpv::command(vec![json!("playlist-shuffle")]).await; }
    apply_crash_state().await;
    let position = playlist_pos().await;
    {
        let mut state = state();
        state.last_pos = position;
        state.suppress_navigation = false;
        state.suppress_state_write = false;
    }
    start_update_interval();
    // PORT-LINK(cava): `startCavaFeed()` once the cava feed exists.
    notify_playlist_update().await;
    song_request::notify_update();
    sync().await;
    log::success("music player is ready");
}

/// TS `stopMusicPlayer`.
pub async fn stop_player() {
    state().suppress_state_write = true;
    // PORT-LINK(cava): `stopCavaFeed()`.
    mpv::stop_event_listener();
    reset_navigation();
    stop_update_interval();
    if !mpv::is_running() { return; }
    mpv::stop().await;
    // Publish the stopped state once; there is no periodic sync.
    sync().await;
}

pub async fn reload_player(restore_mode_from_state: bool) { start_player(restore_mode_from_state).await; }

fn reset_navigation() { let mut state = state(); state.last_pos = None; state.suppress_navigation = true; }

// --- the events of mpv ---------------------------------------------------------------------------------------------------------

fn start_event_listener() {
    mpv::start_event_listener(|event| {
        runtime::spawn(async move {
            match event {
                mpv::Event::EofReached => song_request::on_song_finished().await,
                mpv::Event::PlaylistPos(value) => handle_playlist_pos_changed(&value).await,
            }
        });
    });
}

/// `'next'`, `'prev'` or nothing (TS `getPlaylistNavigationDirection`).
fn navigation_direction(previous: i64, current: i64, length: Option<i64>) -> Option<&'static str> {
    if previous == current { return None; }
    if let Some(length) = length.filter(|length| *length > 1) {
        if current == (previous + 1) % length { return Some("next"); }
        if current == (previous - 1 + length) % length { return Some("prev"); }
    }
    Some(if current > previous { "next" } else { "prev" })
}

async fn handle_playlist_pos_changed(value: &Value) {
    let current = js::to_number(value);
    if !current.is_finite() || current < 0.0 { return; }
    let current = current as i64;
    let length = playlist().await.len() as i64;
    let (previous, suppressed) = { let mut state = state(); let previous = state.last_pos; state.last_pos = Some(current); (previous, state.suppress_navigation) };
    let Some(previous) = previous.filter(|_| !suppressed) else { return };
    let Some(direction) = navigation_direction(previous, current, Some(length)) else { return };
    sleep(100).await;
    sync().await;
    notify_playlist_update().await;
    show();
    emit_event(direction, json!({"music": status(), "direction": direction, "previous_index": previous, "current_index": current}));
}

// --- events and the overlay -------------------------------------------------------------------------------------------------------

/// TS `emitMusicEvent` + MusicEventBridge: `start`, `end`, `next` and `prev` trigger `event_music_<name>`.
pub fn emit_event(name: &'static str, payload: Value) {
    // The tests must not run the owner's `event_music_*` macros.
    #[cfg(test)]
    { EVENTS.lock().unwrap_or_else(|e| e.into_inner()).push((name.to_owned(), payload)); return; }
    #[cfg(not(test))]
    emit_event_for_real(name, payload);
}

#[cfg(test)]
static EVENTS: Mutex<Vec<(String, Value)>> = Mutex::new(Vec::new());

#[cfg(not(test))]
fn emit_event_for_real(name: &'static str, payload: Value) {
    let variables = payload.as_object().cloned().unwrap_or_default();
    runtime::spawn(async move { crate::twitch::events::trigger_configured_event(&format!("event_music_{name}"), variables, None).await; });
}

/// TS `show`: the overlay shows the track for `overlay_duration`; `start` fires when it appears, `end` when it leaves.
pub fn show() {
    registry::notify("notify_music_show", status());
    let (already_active, duration) = { let mut state = state(); let active = state.overlay_timer.is_some(); if let Some(timer) = state.overlay_timer.take() { timer.abort(); } (active, state.overlay_duration) };
    if !already_active { emit_event("start", json!({"music": status()})); }
    let timer = runtime::spawn(async move {
        tokio::time::sleep(duration).await;
        state().overlay_timer = None;
        emit_event("end", json!({"music": status()}));
    });
    state().overlay_timer = Some(timer.abort_handle());
}

// --- playback controls ------------------------------------------------------------------------------------------------------------

fn command_of(parts: &[Value]) -> Vec<Value> { parts.to_vec() }

pub async fn next() { mpv::command(command_of(&[json!("playlist-next"), json!("force")])).await; sync().await; show(); }
pub async fn play() { mpv::command(command_of(&[json!("set_property"), json!("pause"), json!(false)])).await; sync().await; show(); }
pub async fn pause() { mpv::command(command_of(&[json!("set_property"), json!("pause"), json!(true)])).await; sync().await; show(); }
pub async fn back() { mpv::command(command_of(&[json!("playlist-prev"), json!("force")])).await; sync().await; show(); }
pub async fn toggle_pause() { mpv::command(command_of(&[json!("cycle"), json!("pause")])).await; sync().await; }
pub async fn stop_playback() { mpv::command(command_of(&[json!("stop")])).await; sync().await; show(); }

pub async fn set_shuffle(enabled: &Value) {
    let enabled = parse_boolean(enabled, false);
    state().shuffle = enabled;
    if enabled {
        mpv::command(vec![json!("playlist-shuffle")]).await;
        notify_playlist_update().await;
        sync().await;
        return;
    }
    // The original order only comes back by loading the folder again.
    reload_player(false).await;
    sync().await;
}

pub async fn toggle_shuffle() { let current = state().shuffle; set_shuffle(&json!(!current)).await; }

pub async fn set_loop(enabled: &Value) {
    let value = if parse_boolean(enabled, false) { "inf" } else { "no" };
    mpv::command(vec![json!("set_property"), json!("loop-playlist"), json!(value)]).await;
    sync().await;
}

pub async fn toggle_loop() {
    let current = mpv::get_property("loop-playlist").await;
    set_loop(&json!(!(current == json!("inf") || current == json!(true)))).await;
}

pub async fn set_loop_file(enabled: &Value) {
    let value = if parse_boolean(enabled, false) { "inf" } else { "no" };
    mpv::command(vec![json!("set_property"), json!("loop-file"), json!(value)]).await;
    sync().await;
    show();
}

pub async fn toggle_loop_file() {
    let current = mpv::get_property("loop-file").await;
    set_loop_file(&json!(!(current == json!("inf") || current == json!(true)))).await;
}

/// TS `findRegularMusicByInput`: the first file whose name or path equals or contains the query.
fn find_regular_music(input: &Value) -> Option<(String, String)> {
    let query = if input.is_null() { String::new() } else { js::to_string(input).trim().to_lowercase() };
    if query.is_empty() { return None; }
    regular_music_files().into_iter().find_map(|file| {
        let (name, path) = (file["filename"].as_str().unwrap_or_default().to_owned(), file["path"].as_str().unwrap_or_default().to_owned());
        let (lower_name, lower_path) = (name.trim().to_lowercase(), path.trim().to_lowercase());
        (lower_name == query || lower_path == query || lower_name.contains(&query) || lower_path.contains(&query)).then_some((name, path))
    })
}

/// TS `playSong`: `options` pick the song by `path`, `index` or a query (`song`, `query`, `filename`, `title`, `name`).
pub async fn play_song(options: &Value) -> bool {
    let flag = |keys: &[&str], fallback: bool| parse_boolean(keys.iter().find_map(|key| options.get(*key).filter(|v| !v.is_null())).unwrap_or(&Value::Null), fallback);
    let (should_continue, should_restart, should_pause) = (flag(&["continue", "continue_playlist", "continuePlaylist"], true), flag(&["restart"], true), flag(&["pause"], false));
    let wanted_path = options.get("path").filter(|v| js::truthy(v)).map(|path| expand_path(&js::to_string(path)).to_string_lossy().into_owned());
    let wanted_index = options.get("index").filter(|v| !v.is_null()).map(js::to_number);
    let query = ["song", "query", "filename", "title", "name"].iter().find_map(|key| options.get(*key).filter(|v| !v.is_null())).cloned().unwrap_or(Value::Null);
    let files = regular_music_files();

    let target: Option<(String, String)> = if let Some(wanted) = &wanted_path {
        Some(files.iter().find(|file| file["path"].as_str().is_some_and(|path| resolve(path) == resolve(wanted))).map_or_else(|| (file_name(wanted), wanted.clone()), |file| (file["filename"].as_str().unwrap_or_default().to_owned(), wanted.clone())))
    } else if let Some(index) = wanted_index.filter(|index| index.is_finite()) {
        let safe = index.min(files.len() as f64 - 1.0).max(0.0) as usize;
        files.get(safe).map(|file| (file["filename"].as_str().unwrap_or_default().to_owned(), file["path"].as_str().unwrap_or_default().to_owned()))
    } else { find_regular_music(&query) };

    let Some((_, target_path)) = target.filter(|(_, path)| !path.is_empty() && Path::new(path).exists()) else {
        let what = if !query.is_null() { js::to_string(&query) } else if let Some(path) = &wanted_path { path.clone() } else if let Some(index) = wanted_index { js::to_string(&js::number(index)) } else { "missing query".to_owned() };
        log::warn(&format!("music_play_song failed: song not found ({what})"));
        return false;
    };

    if !mpv::is_ready() { start_player(false).await; }
    let index_of = |list: &[Value]| list.iter().position(|item| same_path(&playlist_item_path(item), &target_path));
    if should_continue {
        match index_of(&playlist().await) {
            Some(index) => { mpv::command(vec![json!("set_property"), json!("playlist-pos"), json!(index)]).await; }
            None => {
                mpv::command(vec![json!("loadfile"), json!(target_path), json!("append-play")]).await;
                if let Some(index) = index_of(&playlist().await) { mpv::command(vec![json!("set_property"), json!("playlist-pos"), json!(index)]).await; }
            }
        }
    } else {
        mpv::command(vec![json!("set_property"), json!("loop-playlist"), json!("no")]).await;
        mpv::command(vec![json!("set_property"), json!("keep-open"), json!(true)]).await;
        mpv::command(vec![json!("loadfile"), json!(target_path), json!("replace")]).await;
    }
    if should_restart { sleep(100).await; mpv::command(vec![json!("seek"), json!(0), json!("absolute")]).await; }
    mpv::command(vec![json!("set_property"), json!("pause"), json!(should_pause)]).await;
    sync().await;
    show();
    true
}

/// `volume` is 0..1 here (TS `mpvSetVolume`): the loudness of the Streambot music sink, not of mpv.
async fn set_sink_volume(volume: f64) { audio::sink::set_output_volume(MUSIC_CONFIG_NAME, volume).await; }

pub async fn set_volume(percent: f64) { set_sink_volume(percent / 100.0).await; sync().await; }

pub async fn set_relative_volume(delta: f64) {
    let current = sink_volume_percent().await;
    set_sink_volume((current + delta).clamp(0.0, 100.0) / 100.0).await;
    sync().await;
}

/// TS `updateMusicVolumeFromAudio`: the audio page's volume of `music` follows into the sink.
pub async fn update_volume_from_audio(audio_data: &Value) {
    let music = &audio_data[MUSIC_CONFIG_NAME];
    if music.is_null() { return; }
    let volume = if js::truthy(&music["muted"]) { 0.0 } else { ["current_volume", "default_volume"].iter().find_map(|key| music.get(*key).filter(|v| !v.is_null())).map_or(0.2, js::to_number) };
    set_sink_volume(volume).await;
    sync().await;
}

/// Removes a file from mpv's playlist (by path or name).
pub(crate) async fn remove_from_playlist(file: &str) {
    let Value::Array(items) = mpv::get_property("playlist").await else { return };
    let base = file_name(file);
    let index = items.iter().position(|item| { let item_path = playlist_item_path(item); item_path == file || file_name(&item_path) == base });
    if let Some(index) = index { mpv::command(vec![json!("playlist-remove"), json!(index)]).await; }
}

/// Skips the current song when it is the one about to be deleted.
pub(crate) async fn skip_if_current(target: &Path, name: &str) {
    let current = mpv::get_property("path").await;
    let current_path = current.as_str().unwrap_or_default();
    if current_path == target.to_string_lossy() || file_name(current_path) == name {
        mpv::command(vec![json!("playlist-next"), json!("force")]).await;
        sleep(150).await;
    }
}

/// TS `deleteSong` (the active folder: song requests or the music folder; a request's URL gets blocked).
pub async fn delete_song(filename: &str) -> Result<Value, String> {
    if filename.is_empty() { return Err("filename missing".into()); }
    let safe = file_name(filename);
    let target = active_music_path().join(&safe);
    if !target.exists() { return Err("file not found".into()); }
    let blocked = song_request::block_for_file(&safe);
    skip_if_current(&target, &safe).await;
    remove_from_playlist(&target.to_string_lossy()).await;
    let _ = std::fs::remove_file(&target);
    sleep(150).await;
    notify_playlist_update().await;
    sync().await;
    Ok(json!({"deleted": true, "filename": safe, "blocked_url": blocked}))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tokio::{io::{AsyncBufReadExt, AsyncWriteExt, BufReader}, net::UnixListener};

    /// The music state, the runtime folder and the player are global: the tests run one after the other.
    pub static SERIAL: Mutex<()> = Mutex::new(());

    /// A fake mpv: answers `get_property` from `properties`, records every command, and sends `events`
    /// to whoever observes a property.
    pub struct FakeMpv { pub log: std::sync::Arc<Mutex<Vec<Vec<Value>>>>, task: tokio::task::JoinHandle<()> }

    impl Drop for FakeMpv { fn drop(&mut self) { self.task.abort(); } }

    pub fn fake_mpv(properties: Value, events: Vec<Value>) -> FakeMpv {
        let _ = std::fs::remove_file(mpv::socket_path());
        let listener = UnixListener::bind(mpv::socket_path()).unwrap();
        let log = std::sync::Arc::new(Mutex::new(Vec::new()));
        let recorded = log.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { return };
                let (properties, events, recorded) = (properties.clone(), events.clone(), recorded.clone());
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let request: Value = serde_json::from_str(&line).unwrap();
                        let command = request["command"].as_array().cloned().unwrap_or_default();
                        recorded.lock().unwrap().push(command.clone());
                        // An event first: it is not the reply and has to be skipped.
                        let mut out = format!("{}\n", json!({"event": "idle"}));
                        let data = if command[0] == "get_property" { properties[command[1].as_str().unwrap()].clone() } else { Value::Null };
                        out.push_str(&format!("{}\n", json!({"data": data, "request_id": request["request_id"], "error": "success"})));
                        if command[0] == "observe_property" { for event in &events { out.push_str(&format!("{event}\n")); } }
                        if writer.write_all(out.as_bytes()).await.is_err() { return; }
                    }
                });
            }
        });
        FakeMpv { log, task }
    }

    impl FakeMpv {
        pub fn commands(&self) -> Vec<String> { self.log.lock().unwrap().iter().map(|command| Value::Array(command.clone()).to_string()).collect() }
    }

    /// A temp runtime folder and music folder; everything is reset afterwards.
    pub struct Sandbox { pub root: PathBuf }

    impl Sandbox {
        pub fn new() -> Self {
            let root = std::env::temp_dir().join(format!("streambot-music-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(root.join("music")).unwrap();
            std::fs::create_dir_all(root.join("run")).unwrap();
            *TEST_RUNTIME.lock().unwrap() = Some(root.join("run"));
            *state() = State::default();
            state().music_path = root.join("music");
            state().suppress_state_write = false;
            EVENTS.lock().unwrap().clear();
            Self { root }
        }
        pub fn music(&self, name: &str) -> String { let path = self.root.join("music").join(name); std::fs::write(&path, "x").unwrap(); path.to_string_lossy().into_owned() }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            mpv::remove_dummy_player();
            mpv::stop_event_listener();
            stop_update_interval();
            *state() = State::default();
            *TEST_RUNTIME.lock().unwrap() = None;
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn values_and_paths_are_read_like_ts() {
        assert_eq!(["true", "1", "ON", " enabled ", "nope", ""].map(|value| parse_boolean(&json!(value), true)), [true, true, true, true, true, true]);
        assert_eq!(["false", "0", "off", "Disabled", "nope"].map(|value| parse_boolean(&json!(value), false)), [false, false, false, false, false]);
        assert_eq!((parse_boolean(&Value::Null, true), parse_boolean(&json!(0), true), parse_boolean(&json!(2), false)), (true, false, true));
        assert_eq!(expand_path("$HOME/Music"), home().join("Music"));
        assert_eq!((expand_path("~/x"), expand_path("/srv/m")), (home().join("x"), PathBuf::from("/srv/m")));
        assert!(is_music_file("a.MP3") && is_music_file("b.opus") && !is_music_file("c.txt") && !is_music_file("mp3"));
        assert_eq!((seconds_to_ms(&json!(1.2345)), seconds_to_ms(&Value::Null), seconds_to_ms(&json!("x"))), (1235, 0, 0));
    }

    #[test]
    fn the_music_section_is_applied_with_its_defaults() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        *state() = State::default();
        let mut music: Map<String, Value> = [("path".to_owned(), json!("$HOME/m")), ("songrequest".to_owned(), json!("true")), ("overlay_duration".to_owned(), json!("x")), ("playerctl".to_owned(), json!("off")), ("mprisScript".to_owned(), json!(" /x.so "))].into_iter().collect();
        apply_config(&music);
        { let state = state(); assert_eq!((state.music_path.clone(), state.song_request_enabled, state.overlay_duration, state.mpris_enabled, state.mpris_script.clone()), (home().join("m"), true, Duration::from_millis(15_000), false, "/x.so".to_owned())); }
        music.insert("songrequest".into(), json!(false));
        music.insert("overlay_duration".into(), json!(2500));
        apply_config(&music);
        { let state = state(); assert_eq!((state.song_request_enabled, state.overlay_duration), (false, Duration::from_millis(2500))); }
        *state() = State::default();
    }

    #[test]
    fn the_player_arguments_and_volume_follow_the_config() {
        assert_eq!(mpris_args(false, "", &|_| true), Vec::<String>::new());
        assert_eq!(mpris_args(true, "/s/mpris.so", &|path| path == Path::new("/s/mpris.so")), vec!["--script=/s/mpris.so"]);
        assert_eq!(mpris_args(true, "/missing.so", &|_| false), Vec::<String>::new());
        assert_eq!(mpris_args(true, "", &|path| path == Path::new("/etc/mpv/scripts/mpris.so")), Vec::<String>::new(), "auto-loaded scripts need no argument");
        assert_eq!(mpris_args(true, "", &|path| path == Path::new("/usr/lib/mpv-mpris/mpris.so")), vec!["--script=/usr/lib/mpv-mpris/mpris.so"]);
        assert_eq!((initial_volume_percent(&Value::Null), initial_volume_percent(&json!({"muted": true})), initial_volume_percent(&json!({"current_volume": 0.456})), initial_volume_percent(&json!({"default_volume": 7})), initial_volume_percent(&json!({"current_volume": "x"}))), (20, 0, 46, 100, 20));
    }

    #[test]
    fn navigation_is_next_or_prev_with_wrap_around() {
        assert_eq!([navigation_direction(1, 1, Some(5)), navigation_direction(1, 2, Some(5)), navigation_direction(4, 0, Some(5)), navigation_direction(0, 4, Some(5)), navigation_direction(0, 3, Some(5)), navigation_direction(3, 0, None), navigation_direction(0, 3, None)],
            [None, Some("next"), Some("next"), Some("prev"), Some("next"), Some("prev"), Some("next")]);
    }

    #[tokio::test]
    async fn the_status_reads_everything_from_mpv_and_the_crash_state_follows() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let sandbox = Sandbox::new();
        let track = sandbox.music("a.mp3");
        sandbox.music("b.flac");
        sandbox.music("notes.txt");
        let fake = fake_mpv(json!({"duration": 100.5, "time-pos": 12.25, "filename": "a.mp3", "media-title": "A", "pause": false, "path": track, "loop-playlist": "inf", "loop-file": "no",
            "metadata": {"title": "Title", "ARTIST": "Artist"}, "playlist": [{"filename": track}, {"filename": sandbox.root.join("music/b.flac").to_string_lossy()}]}), vec![]);
        mpv::install_dummy_player();
        sync().await;
        let status = status();
        assert_eq!((status["status"].clone(), status["title"].clone(), status["artist"].clone(), status["album"].clone()), (json!("playing"), json!("Title"), json!("Artist"), json!("")));
        assert_eq!((status["position"].clone(), status["duration"].clone(), status["progress_percentage"].clone()), (json!(12250), json!(100500), json!(12.189054726368159)));
        assert_eq!((status["loop"].clone(), status["loop_file"].clone(), status["loop_playlist"].clone(), status["playlist_length"].clone(), status["volume"].clone()), (json!(true), json!(false), json!("inf"), json!(2), json!(20)));
        assert_eq!(status["track"]["filename"], "a.mp3");
        assert_eq!(status["songrequest"]["enabled"], false);
        assert_eq!(song_text(), "Artist - Title");

        let saved = read_crash_state().unwrap();
        assert_eq!((saved["path"].clone(), saved["filename"].clone(), saved["progress"].clone(), saved["paused"].clone(), saved["songrequest_queue"].clone()), (json!(track), json!("a.mp3"), json!(12250), json!(false), json!([])));
        assert!(!song_text().is_empty() && fake.commands().iter().any(|command| command == r#"["get_property","metadata"]"#));
    }

    #[tokio::test]
    async fn without_mpv_the_idle_state_is_published() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let sandbox = Sandbox::new();
        sandbox.music("a.mp3");
        start_player(false).await;
        assert_eq!((status()["status"].clone(), status()["title"].clone(), status()["playlist_length"].clone()), (json!("playing"), json!(""), json!(1)));
        // TS reads the missing position as `Number(null)` = 0, so even an empty playlist reports index 0.
        assert_eq!((playlist_update_payload()["current_index"].clone(), playlist_update_payload()["playlist_length"].clone()), (json!(0), json!(0)));
        assert!(!state().suppress_state_write);
    }

    #[tokio::test]
    async fn the_playlist_window_is_centered_on_the_current_song() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let _sandbox = Sandbox::new();
        let items: Vec<Value> = (0..40).map(|index| json!({"filename": format!("/m/{index}.mp3")})).collect();
        let _fake = fake_mpv(json!({"playlist": items, "playlist-pos": 25}), vec![]);
        mpv::install_dummy_player();
        notify_playlist_update().await;
        let payload = playlist_update_payload();
        assert_eq!((payload["playlist_length"].clone(), payload["current_index"].clone(), payload["window_start"].clone(), payload["window_end"].clone()), (json!(40), json!(25), json!(15), json!(35)));
        assert_eq!((payload["files"].as_array().unwrap().len(), payload["files"][0]["filename"].clone()), (21, json!("/m/15.mp3")));
    }

    #[tokio::test]
    async fn controls_send_the_mpv_commands_and_show_the_overlay() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let _sandbox = Sandbox::new();
        let fake = fake_mpv(json!({"loop-playlist": "no", "loop-file": "inf"}), vec![]);
        mpv::install_dummy_player();
        next().await;
        pause().await;
        toggle_loop().await;
        toggle_loop_file().await;
        set_loop(&json!("yes")).await;
        let commands = fake.commands();
        for expected in [r#"["playlist-next","force"]"#, r#"["set_property","pause",true]"#, r#"["set_property","loop-playlist","inf"]"#, r#"["set_property","loop-file","no"]"#] {
            assert!(commands.iter().any(|command| command == expected), "{expected} in {commands:?}");
        }
        // The overlay appears once (start) until it timed out.
        let events: Vec<String> = EVENTS.lock().unwrap().iter().map(|(name, _)| name.clone()).collect();
        assert_eq!(events.iter().filter(|name| *name == "start").count(), 1, "{events:?}");
    }

    #[tokio::test]
    async fn play_song_finds_the_song_and_continues_the_playlist() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let sandbox = Sandbox::new();
        let first = sandbox.music("Alpha.mp3");
        let second = sandbox.music("Beta Song.mp3");
        let fake = fake_mpv(json!({"playlist": [{"filename": first}, {"filename": second}]}), vec![]);
        mpv::install_dummy_player();
        assert!(play_song(&json!({"song": "beta"})).await);
        assert!(fake.commands().iter().any(|command| command == r#"["set_property","playlist-pos",1]"#), "{:?}", fake.commands());
        assert!(fake.commands().iter().any(|command| command == r#"["seek",0,"absolute"]"#));
        assert!(fake.commands().iter().any(|command| command == r#"["set_property","pause",false]"#));
        assert!(!play_song(&json!({"song": "gamma"})).await);
        assert!(!play_song(&json!({})).await);
        assert!(play_song(&json!({"index": 99, "continue": false, "restart": false, "pause": true})).await, "an index is clamped");
        assert!(fake.commands().iter().any(|command| command.starts_with(r#"["loadfile","#) && command.ends_with(r#""replace"]"#)), "{:?}", fake.commands());
        assert!(fake.commands().iter().any(|command| command == r#"["set_property","keep-open",true]"#) && fake.commands().iter().any(|command| command == r#"["set_property","pause",true]"#));
    }

    #[tokio::test]
    async fn deleting_a_song_skips_it_removes_it_from_the_playlist_and_the_disk() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let sandbox = Sandbox::new();
        let target = sandbox.music("Old.mp3");
        let fake = fake_mpv(json!({"path": target, "playlist": [{"filename": "/other.mp3"}, {"filename": target}]}), vec![]);
        mpv::install_dummy_player();
        assert_eq!(delete_song("../../Old.mp3").await.unwrap(), json!({"deleted": true, "filename": "Old.mp3", "blocked_url": null}));
        assert!(!Path::new(&target).exists());
        let commands = fake.commands();
        assert!(commands.iter().any(|command| command == r#"["playlist-next","force"]"#) && commands.iter().any(|command| command == r#"["playlist-remove",1]"#), "{commands:?}");
        assert_eq!(delete_song("Old.mp3").await.unwrap_err(), "file not found");
        assert_eq!(delete_song("").await.unwrap_err(), "filename missing");
    }

    #[tokio::test]
    async fn the_event_socket_reports_song_ends_and_position_changes() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let _sandbox = Sandbox::new();
        let _fake = fake_mpv(json!({}), vec![json!({"event": "property-change", "name": "eof-reached", "data": false}), json!({"event": "property-change", "name": "eof-reached", "data": true}),
            json!({"event": "property-change", "name": "playlist-pos", "data": 3}), json!({"event": "other"})]);
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        mpv::start_event_listener(move |event| { let _ = sender.send(match event { mpv::Event::EofReached => "eof".to_owned(), mpv::Event::PlaylistPos(value) => format!("pos {value}") }); });
        let first = tokio::time::timeout(Duration::from_secs(2), receiver.recv()).await.unwrap().unwrap();
        let second = tokio::time::timeout(Duration::from_secs(2), receiver.recv()).await.unwrap().unwrap();
        assert_eq!((first.as_str(), second.as_str()), ("eof", "pos 3"));
        mpv::stop_event_listener();
    }

    #[tokio::test]
    async fn the_crash_state_brings_back_the_song_and_position() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let sandbox = Sandbox::new();
        let first = sandbox.music("a.mp3");
        let second = sandbox.music("b.mp3");
        let fake = fake_mpv(json!({"playlist": [{"filename": first}, {"filename": second}]}), vec![]);
        mpv::install_dummy_player();
        state().pending_crash = Some(json!({"path": second, "filename": "b.mp3", "progress": 61500, "paused": true}));
        apply_crash_state().await;
        let commands = fake.commands();
        assert!(commands.iter().any(|command| command == r#"["set_property","playlist-pos",1]"#), "{commands:?}");
        assert!(commands.iter().any(|command| command == r#"["seek",61.5,"absolute"]"#));
        assert!(commands.iter().any(|command| command == r#"["set_property","pause",true]"#));
        assert!(state().pending_crash.is_none());
    }

    #[test]
    fn the_runtime_files_never_leave_the_runtime_folder() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let sandbox = Sandbox::new();
        let run = sandbox.root.join("run");
        assert_eq!((mpv::socket_path(), song_request_path(), state_path(), thumbnail_path()), (run.join(SOCKET), run.join("songrequests"), run.join("streambot-music-state.json"), run.join("streambot-music-thumbnail.png")));
    }
}

/// The template variables `musicinfo`, `musictext`, `music` and `songrequest` (TS `getTemplateVariables`).
pub fn init() {
    use crate::macros::context::register;
    register("musicinfo", |_| status());
    register("musictext", |_| json!(song_text()));
    register("music", |data| {
        json!({"status": status(), "text": song_text(), "active_path": active_music_path().to_string_lossy(), "regular_files": regular_music_files(),
            "songrequest": song_request::template_state(data), "songrequest_enabled": is_song_request_enabled()})
    });
    register("songrequest", song_request::template_state);
}
