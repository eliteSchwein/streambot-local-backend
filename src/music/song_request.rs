//! Song requests (TS MusicHelper): viewers request a YouTube video or Deezer track, it is downloaded into
//! the request folder and queued behind mpv's playlist; a finished song deletes its file.
use super::{is_music_file, mpv, notify_playlist_update, playlist, playlist_item_path, song_request_path, state, sync, tools};
use crate::{abstracts::macro_task::Variables, internal::log, macros::{js, template}, server::registry};
use serde_json::{json, Map, Value};
use std::{path::Path, sync::{LazyLock, Mutex}, time::Duration};
use url::Url;

static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(30)).build().expect("http client"));

/// The queue and what is known about each request (keyed by the normalized URL, files by name).
#[derive(Default)]
pub struct Requests {
    pub queue: Vec<String>,
    pub titles: Map<String, Value>,
    pub requesters: Map<String, Value>,
    pub added_at: Map<String, Value>,
    pub queries: Map<String, Value>,
    pub blocklist: Vec<String>,
    pub current_index: usize,
    pub busy: bool,
}

impl Requests {
    /// The queue forgets everything (TS `clearSongRequestRuntimeState`).
    pub fn clear(&mut self) {
        self.current_index = 0;
        self.queue.clear();
        for map in [&mut self.titles, &mut self.requesters, &mut self.added_at, &mut self.queries] { map.clear(); }
        self.busy = false;
    }

    /// Who asked, when and with what; the file mapping stays until the file is deleted.
    pub fn forget(&mut self, url: &str) { for map in [&mut self.requesters, &mut self.added_at, &mut self.queries] { map.shift_remove(url); } }

    fn filename_for_url(&self, url: &str) -> Option<String> { self.titles.iter().find(|(_, mapped)| mapped.as_str() == Some(url)).map(|(filename, _)| filename.clone()) }
}

/// The files of the request folder (TS `getSongRequestFiles`).
pub fn files() -> Vec<String> {
    let directory = song_request_path();
    let Ok(entries) = std::fs::read_dir(&directory) else { return Vec::new() };
    entries.flatten().map(|entry| directory.join(entry.file_name()).to_string_lossy().into_owned()).collect()
}

/// TS `getSongRequestState`: the `songrequest` part of the music status and of the templates.
pub fn state_value() -> Value {
    let state = state();
    let requests = &state.requests;
    json!({
        "enabled": state.song_request_enabled, "busy": requests.busy, "path": song_request_path().to_string_lossy(),
        "queue": requests.queue, "queue_length": requests.queue.len(), "queue_position": requests.current_index,
        "current_url": requests.queue.get(requests.current_index), "next_url": requests.queue.get(requests.current_index + 1),
        "title_map": requests.titles, "blocklist": requests.blocklist,
    })
}

/// The `songrequest` template variable: the state plus the requested query and the current game.
pub fn template_state(data: &Value) -> Value {
    let mut value = state_value();
    let query = ["url", "input"].iter().find_map(|key| data.get(*key).filter(|v| !v.is_null())).cloned().unwrap_or_else(|| json!(""));
    let game = crate::overlay::theme::game_info()["data"].clone();
    if let Some(map) = value.as_object_mut() {
        map.insert("query".into(), query);
        map.insert("game_id".into(), if game["game_id"].is_null() { json!(0) } else { game["game_id"].clone() });
        map.insert("game_name".into(), if game["game_name"].is_null() { json!("") } else { game["game_name"].clone() });
    }
    value
}

/// TS `getSongRequestUpdatePayload`: the pending requests from the current one on.
pub fn update_payload() -> Value {
    let state = state();
    let requests = &state.requests;
    let start = requests.current_index;
    let items: Vec<Value> = requests.queue.iter().enumerate().skip(start).map(|(index, url)| {
        let filename = requests.filename_for_url(url);
        json!({
            "id": url, "index": index, "url": url, "query": requests.queries.get(url).filter(|v| !v.is_null()).cloned().unwrap_or_else(|| json!(url)),
            "username": requests.requesters.get(url).filter(|v| !v.is_null()).cloned().unwrap_or_else(|| json!("")),
            "requested_at": requests.added_at.get(url).cloned().unwrap_or(Value::Null),
            "filename": filename, "title": filename.as_ref().map(|name| Path::new(name).file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default()),
            "current": index == requests.current_index,
        })
    }).collect();
    json!({"enabled": state.song_request_enabled, "busy": requests.busy, "current_index": requests.current_index, "total": items.len(), "items": items})
}

/// TS `notifySongRequestUpdate`.
pub fn notify_update() -> Value {
    let payload = update_payload();
    registry::notify("notify_song_request_update", payload.clone());
    payload
}

/// TS `restoreSongRequestRuntimeStateFromCrash`: the queue of the last run.
pub fn restore_runtime(saved: Option<&Value>, restore_enabled_state: bool) {
    let Some(saved) = saved else { return };
    let mut state = state();
    if restore_enabled_state && saved["songrequest_enabled"] == json!(true) { state.song_request_enabled = true; }
    if let Some(blocklist) = saved["songrequest_blocklist"].as_array() { state.requests.blocklist = blocklist.iter().map(js::to_string).collect(); }
    if !state.song_request_enabled { return; }
    let requests = &mut state.requests;
    if let Some(queue) = saved["songrequest_queue"].as_array() { requests.queue = queue.iter().map(js::to_string).collect(); }
    for (key, target) in [("songrequest_title_map", &mut requests.titles), ("songrequest_requester_map", &mut requests.requesters), ("songrequest_added_at_map", &mut requests.added_at), ("songrequest_query_map", &mut requests.queries)] {
        if let Some(map) = saved[key].as_object() { *target = map.clone(); }
    }
    let index = js::to_number(&saved["songrequest_current_index"]);
    if index.is_finite() { requests.current_index = index.max(0.0) as usize; }
}

/// TS `deleteSong` for a request file: its URL is blocked from now on; returns it.
pub fn block_for_file(filename: &str) -> Value {
    let mut state = state();
    let url = state.requests.titles.shift_remove(filename).and_then(|url| url.as_str().map(str::to_owned));
    if let Some(url) = &url { if !state.requests.blocklist.contains(url) { state.requests.blocklist.push(url.clone()); } }
    url.map_or(Value::Null, Value::String)
}

/// TS `appendMissingDownloadedSongs`: downloaded files mpv does not know yet join its playlist.
pub async fn append_missing_downloaded_songs() -> bool {
    if !mpv::is_ready() { return false; }
    let known: Vec<String> = playlist().await.iter().map(playlist_item_path).collect();
    let mut changed = false;
    for file in files().into_iter().filter(|file| is_music_file(file)) {
        if !Path::new(&file).exists() || known.contains(&file) { continue; }
        mpv::command(vec![json!("loadfile"), json!(file), json!("append-play")]).await;
        changed = true;
    }
    changed
}

/// The song ended (`eof-reached`): its file and request go, the next one is queued (TS `handleSongFinished`).
pub async fn on_song_finished() {
    {
        let mut state = state();
        if !state.song_request_enabled || state.requests.busy { return; }
        state.requests.busy = true;
    }
    handle_next().await;
    sync().await;
    state().requests.busy = false;
}

async fn handle_next() {
    let completed = { let state = state(); state.requests.queue.get(state.requests.current_index).cloned() };
    let current = mpv::get_property("path").await;
    if let Some(path) = current.as_str().filter(|path| path.starts_with(&*song_request_path().to_string_lossy()) && Path::new(path).exists()) {
        state().requests.titles.shift_remove(&super::file_name(path));
        let _ = std::fs::remove_file(path);
    }
    {
        let mut state = state();
        let requests = &mut state.requests;
        if let Some(url) = completed { requests.forget(&url); }
        requests.current_index += 1;
    }
    append_missing_downloaded_songs().await;
    notify_update();
}

// --- urls ---------------------------------------------------------------------------------------------------

fn hostname_of(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default().to_lowercase();
    host.strip_prefix("www.").map(str::to_owned).unwrap_or(host)
}

fn query_value(url: &Url, key: &str) -> Option<String> { url.query_pairs().find(|(name, _)| name == key).map(|(_, value)| value.into_owned()) }

/// TS `normalizeSongRequestUrl`: one canonical address per YouTube video or Deezer track.
pub fn normalize_url(input: &str) -> Result<String, String> {
    let url = Url::parse(input.trim()).map_err(|_| "Invalid URL".to_owned())?;
    let hostname = hostname_of(&url);
    if hostname == "youtu.be" {
        let id = url.path().replacen('/', "", 1).trim().to_owned();
        if id.is_empty() { return Err("Invalid YouTube URL.".into()); }
        return Ok(format!("https://www.youtube.com/watch?v={id}"));
    }
    if ["youtube.com", "m.youtube.com", "music.youtube.com"].contains(&hostname.as_str()) {
        let Some(id) = query_value(&url, "v").filter(|id| !id.is_empty()) else { return Err("Only single YouTube videos are supported.".into()) };
        return Ok(format!("https://www.youtube.com/watch?v={id}"));
    }
    if hostname == "link.deezer.com" { return Ok(input.trim().to_owned()); }
    if hostname == "deezer.com" || hostname.ends_with(".deezer.com") {
        let parts: Vec<&str> = url.path().split('/').filter(|part| !part.is_empty()).collect();
        let track = parts.iter().position(|part| *part == "track").and_then(|index| parts.get(index + 1));
        let Some(id) = track else { return Err("Only single Deezer tracks are supported.".into()) };
        return Ok(format!("https://www.deezer.com/track/{id}"));
    }
    Err("Only YouTube videos and Deezer tracks are supported.".into())
}

fn is_youtube(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| ["youtube.com", "m.youtube.com", "music.youtube.com", "youtu.be"].contains(&hostname_of(&url).as_str()))
}

/// TS `unwrapDeezerLinkUrl`: the real address inside a `link.deezer.com` redirect.
fn unwrap_deezer_link(input: &str) -> String {
    let Ok(url) = Url::parse(input) else { return input.to_owned() };
    ["dest", "awf", "gwf", "iwf"].iter().find_map(|key| query_value(&url, key)).unwrap_or_else(|| input.to_owned())
}

/// TS `resolveRedirectUrl`: where the first answer points (the address itself without a redirect or on an error).
async fn resolve_redirect(input: &str) -> String {
    let Ok(response) = HTTP.get(input).send().await else { return input.to_owned() };
    let Some(location) = response.headers().get(reqwest::header::LOCATION).and_then(|value| value.to_str().ok()) else { return input.to_owned() };
    Url::parse(input).and_then(|base| base.join(location)).map_or_else(|_| input.to_owned(), |url| url.to_string())
}

pub fn is_blocked(input: &str) -> bool { normalize_url(input).is_ok_and(|url| state().requests.blocklist.contains(&url)) }
pub fn is_already_present(input: &str) -> bool { normalize_url(input).is_ok_and(|url| state().requests.queue.contains(&url)) }

// --- downloads ------------------------------------------------------------------------------------------------

static STREAMRIP: Mutex<Option<&'static str>> = Mutex::new(None);

/// TS `getStreamripCommand`: `rip` or `streamrip`, whichever answers `--help`.
async fn streamrip_command() -> Result<&'static str, String> {
    if let Some(command) = *STREAMRIP.lock().unwrap_or_else(|e| e.into_inner()) { return Ok(command); }
    for command in ["rip", "streamrip"] {
        if tools::run(command, &["--help"]).await.is_ok() { *STREAMRIP.lock().unwrap_or_else(|e| e.into_inner()) = Some(command); return Ok(command); }
    }
    Err("streamrip CLI not found. Expected either \"rip\" or \"streamrip\" in PATH.".into())
}

fn yt_dlp_arguments(directory: &str, url: &str) -> Vec<String> {
    let mut arguments: Vec<String> = ["--extract-audio", "--audio-format", "mp3", "--audio-quality", "0", "--embed-metadata", "--embed-thumbnail", "--convert-thumbnails", "png",
        "--parse-metadata", "%(artist,creator,uploader)s:%(meta_artist)s", "--parse-metadata", "%(title)s:%(meta_title)s", "--no-playlist", "-o"].iter().map(|arg| (*arg).to_owned()).collect();
    arguments.push(format!("{directory}/%(artist,creator,uploader)s - %(title).200B [%(id)s].%(ext)s"));
    arguments.push(url.to_owned());
    arguments
}

async fn run_logged(program: &str, arguments: &[String]) -> Result<(), String> {
    let borrowed: Vec<&str> = arguments.iter().map(String::as_str).collect();
    tools::run(program, &borrowed).await.map(|output| { if !output.trim().is_empty() { log::debug(output.trim()); } })
}

async fn download(url: &str) -> Result<(), String> {
    let directory = song_request_path().to_string_lossy().into_owned();
    if is_youtube(url) {
        log::regular(&format!("download songrequest with yt-dlp: {url}"));
        return run_logged("yt-dlp", &yt_dlp_arguments(&directory, url)).await;
    }
    let outcome = async {
        let command = streamrip_command().await?;
        log::regular(&format!("download songrequest with {command}: {url}"));
        run_logged(command, &["-ndb".to_owned(), "-f".to_owned(), directory.clone(), "url".to_owned(), url.to_owned()]).await
    }.await;
    if let Err(error) = outcome { log::warn("streamrip failed"); log::warn(&error); return Err("songrequest download failed".into()); }
    Ok(())
}

// --- requests ----------------------------------------------------------------------------------------------------

/// TS `clearSongRequestCache`: the queue and the downloads go.
pub fn clear_cache() {
    state().requests.clear();
    let directory = song_request_path();
    let _ = std::fs::remove_dir_all(&directory);
    let _ = std::fs::create_dir_all(&directory);
}

/// TS `addSongRequest`: queues and downloads the request; `false` when it was refused or failed.
pub async fn add(url: &str, username: &str) -> bool {
    if !state().song_request_enabled { log::warn("songrequest failed: songrequests are disabled"); return false; }
    let original = url.trim().to_owned();
    let mut normalized = match normalize_url(&original) { Ok(url) => url, Err(error) => { log::warn(&format!("songrequest failed: {error}")); return false } };
    if normalized.contains("link.deezer.com") {
        let redirected = resolve_redirect(&normalized).await;
        normalized = match normalize_url(&unwrap_deezer_link(&redirected)) { Ok(url) => url, Err(error) => { log::warn(&format!("songrequest failed: {error}")); return false } };
    }
    {
        let mut state = state();
        if state.requests.blocklist.contains(&normalized) { drop(state); log::warn(&format!("songrequest failed: blocked url {normalized}")); return false; }
        if state.requests.queue.contains(&normalized) { drop(state); log::warn(&format!("songrequest failed: already queued {normalized}")); return false; }
        let requests = &mut state.requests;
        requests.queue.push(normalized.clone());
        requests.requesters.insert(normalized.clone(), json!(username.trim()));
        requests.added_at.insert(normalized.clone(), json!(chrono::Utc::now().timestamp_millis()));
        requests.queries.insert(normalized.clone(), json!(original));
    }
    let _ = std::fs::create_dir_all(song_request_path());
    let before = files();
    if let Err(error) = download(&normalized).await {
        // Unlike TS, a failed download does not leave a request without a file in the queue.
        log::warn(&format!("songrequest failed: {error}"));
        let mut state = state();
        state.requests.queue.retain(|queued| *queued != normalized);
        state.requests.forget(&normalized);
        return false;
    }
    if let Some(created) = files().into_iter().find(|file| !before.contains(file)) {
        state().requests.titles.insert(super::file_name(&created), json!(normalized));
    }
    if !mpv::is_ready() {
        log::regular("mpv not running, starting music player after songrequest");
        super::start_player(false).await;
    } else if append_missing_downloaded_songs().await {
        super::sleep(250).await;
    }
    notify_playlist_update().await;
    notify_update();
    sync().await;
    true
}

/// TS `toggleSongRequest`.
pub async fn toggle() -> bool {
    let enabled = { let mut state = state(); state.song_request_enabled = !state.song_request_enabled; state.song_request_enabled };
    if !enabled { clear_cache(); }
    super::reload_player(false).await;
    notify_update();
    sync().await;
    if let Some(client) = crate::twitch::client() {
        let message = crate::locale::translate(if enabled { "music.requests_enabled" } else { "music.requests_disabled" }, &[]);
        crate::internal::runtime::spawn(async move { client.announce(&message, "primary", None).await; });
    }
    log::regular(if enabled { "songrequests enabled" } else { "songrequests disabled" });
    enabled
}

/// TS `removeSongRequest`: a pending request by index, or by its url / query.
pub async fn remove(id: &Value, url: &Value, index: Option<f64>) -> Result<Value, String> {
    let wanted = [url, id].into_iter().find(|value| !value.is_null()).map(|value| js::to_string(value).trim().to_owned()).unwrap_or_default();
    let found: Option<usize> = {
        let state = state();
        let requests = &state.requests;
        match index {
            Some(index) if index.is_finite() && index.fract() == 0.0 => Some(index as i64).filter(|index| *index >= 0).map(|index| index as usize),
            _ if !wanted.is_empty() => requests.queue.iter().enumerate().position(|(position, queued)| position >= requests.current_index && (*queued == wanted || requests.queries.get(queued).and_then(Value::as_str) == Some(wanted.as_str()))),
            _ => None,
        }
    };
    let (index, url, query, file) = {
        let state = state();
        let requests = &state.requests;
        let Some(index) = found.filter(|index| *index >= requests.current_index && *index < requests.queue.len()) else { return Err("song request not found".into()) };
        let url = requests.queue[index].clone();
        (index, url.clone(), requests.queries.get(&url).cloned().unwrap_or_else(|| json!(url)), requests.filename_for_url(&url))
    };
    // Only files of the song-request folder are ever touched.
    if let Some(name) = file {
        let path = song_request_path().join(&name);
        if super::resolve(&path.to_string_lossy()).starts_with(super::resolve(&song_request_path().to_string_lossy())) && name == super::file_name(&name) {
            super::remove_from_playlist(&path.to_string_lossy()).await;
            let _ = std::fs::remove_file(&path);
            state().requests.titles.shift_remove(&name);
        }
    }
    {
        let mut state = state();
        state.requests.queue.remove(index);
        state.requests.forget(&url);
    }
    notify_playlist_update().await;
    notify_update();
    sync().await;
    Ok(json!({"removed": true, "id": url, "index": index, "url": url, "query": query}))
}

// --- macros -------------------------------------------------------------------------------------------------------

/// Who asked: the first of these variables that is set (TS `variables.displayUserName ?? ...`).
fn requester(variables: &Variables) -> String {
    let first = ["displayUserName", "userDisplayName", "userName", "username"].iter().find_map(|key| variables.get(key).filter(|v| !v.is_null()));
    let name = first.or_else(|| { let user = variables.get("user").unwrap_or(Value::Null); [user["displayName"].clone(), user["name"].clone()].into_iter().find(|v| !v.is_null()) });
    name.map(|name| js::to_string(&name).trim().to_owned()).unwrap_or_default()
}

fn refresh_template(variables: &Variables, extra: Option<&str>) {
    let mut context = variables.snapshot();
    if let Some(url) = extra { context.insert("url".into(), json!(url)); }
    variables.set("songrequest", template_state(&Value::Object(context)));
}

/// The `song_request` task of the `music` channel and of `function`.
pub async fn request_task(data: &Value, variables: &Variables) {
    if !js::truthy(&data["url"]) { log::warn("music song_request requires url"); return; }
    let context = { let mut all = variables.snapshot(); all.insert("variables".into(), variables.to_value()); Value::Object(all) };
    let url = template::fill(&js::to_string(&data["url"]), &context);
    if !add(&url, &requester(variables)).await { log::warn("music song_request failed"); }
    // Macro variables are copied when the macro starts; the next task has to see the result.
    refresh_template(variables, Some(&url));
}

pub async fn toggle_task(variables: &Variables) {
    toggle().await;
    refresh_template(variables, None);
}

pub fn register_apis() -> Result<(), String> {
    use crate::{abstracts::api::FnApi, server::apis::register};
    register(FnApi::post("music/songrequest/toggle", "music_songrequest_toggle", |_| async { let enabled = toggle().await; json!({"status": "okay", "enabled": enabled, "songrequest": super::status()}) }))?;
    register(FnApi::post("music/song-requests/remove", "music_song_request_remove", |data| async move {
        // `data?.index !== undefined ? Number(data.index) : undefined`: a null index is 0.
        let index = data.get("index").map(js::to_number);
        match remove(&data["id"], if data["url"].is_null() { &data["query"] } else { &data["url"] }, index).await {
            Ok(result) => result,
            Err(message) => json!({"error": true, "message": message}),
        }
    }))?;
    crate::macros::tasks::register_function("song_request", |data, variables| Box::pin(async move { request_task(&data, variables).await; Ok(()) }));
    crate::macros::tasks::register_function("song_request_toggle", |_, variables| Box::pin(async move { toggle_task(variables).await; Ok(()) }));
    Ok(())
}

/// What a request download does to the playlist, for the callers outside this module.
pub async fn refresh_playlist() { notify_playlist_update().await; notify_update(); sync().await; }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_queue_state_and_payload_follow_the_current_index() {
        let _serial = crate::music::tests::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut state = state();
            state.requests.clear();
            state.requests.queue = vec!["https://a".into(), "https://b".into(), "https://c".into()];
            state.requests.current_index = 1;
            state.requests.titles.insert("Artist - Song [x].mp3".into(), json!("https://b"));
            state.requests.requesters.insert("https://b".into(), json!("viewer"));
            state.requests.added_at.insert("https://b".into(), json!(1700000000000i64));
            state.requests.queries.insert("https://b".into(), json!("https://youtu.be/x"));
            state.song_request_enabled = true;
        }
        let value = state_value();
        assert_eq!((value["current_url"].clone(), value["next_url"].clone(), value["queue_length"].clone()), (json!("https://b"), json!("https://c"), json!(3)));
        let payload = update_payload();
        assert_eq!((payload["total"].clone(), payload["current_index"].clone()), (json!(2), json!(1)));
        assert_eq!(payload["items"][0], json!({"id": "https://b", "index": 1, "url": "https://b", "query": "https://youtu.be/x", "username": "viewer", "requested_at": 1700000000000i64,
            "filename": "Artist - Song [x].mp3", "title": "Artist - Song [x]", "current": true}));
        assert_eq!((payload["items"][1]["filename"].clone(), payload["items"][1]["title"].clone(), payload["items"][1]["username"].clone()), (Value::Null, Value::Null, json!("")));
        *state() = Default::default();
    }

    #[test]
    fn a_crash_state_restores_the_queue_only_when_requests_are_on() {
        let _serial = crate::music::tests::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        *state() = Default::default();
        let saved = json!({"songrequest_enabled": true, "songrequest_queue": ["u1", "u2"], "songrequest_title_map": {"f.mp3": "u1"}, "songrequest_blocklist": ["bad"], "songrequest_current_index": 1});
        restore_runtime(Some(&saved), false);
        assert!(!state().song_request_enabled);
        { let state = state(); assert_eq!((state.requests.blocklist.clone(), state.requests.queue.clone()), (vec!["bad".to_owned()], Vec::<String>::new())); }
        restore_runtime(Some(&saved), true);
        let restored = state();
        assert!(restored.song_request_enabled);
        assert_eq!((restored.requests.queue.clone(), restored.requests.current_index, restored.requests.titles.get("f.mp3").cloned()), (vec!["u1".to_owned(), "u2".to_owned()], 1, Some(json!("u1"))));
        drop(restored);
        *state() = Default::default();
    }

    #[test]
    fn deleting_a_request_file_blocks_its_url_once() {
        let _serial = crate::music::tests::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        *state() = Default::default();
        state().requests.titles.insert("a.mp3".into(), json!("https://x"));
        assert_eq!(block_for_file("a.mp3"), json!("https://x"));
        assert_eq!(block_for_file("a.mp3"), Value::Null);
        assert_eq!(state().requests.blocklist, vec!["https://x".to_owned()]);
        *state() = Default::default();
    }

    #[test]
    fn urls_are_reduced_to_one_address_per_video_or_track() {
        let ok = |input: &str| normalize_url(input).unwrap();
        assert_eq!(ok(" https://youtu.be/abc123 "), "https://www.youtube.com/watch?v=abc123");
        assert_eq!(ok("https://m.youtube.com/watch?v=abc&list=x&t=5"), "https://www.youtube.com/watch?v=abc");
        assert_eq!(ok("https://music.youtube.com/watch?v=zzz"), "https://www.youtube.com/watch?v=zzz");
        assert_eq!(ok("https://www.deezer.com/en/track/12345?utm=1"), "https://www.deezer.com/track/12345");
        assert_eq!(ok("https://link.deezer.com/s/abc "), "https://link.deezer.com/s/abc");
        let err = |input: &str| normalize_url(input).unwrap_err();
        assert_eq!(err("https://youtu.be/"), "Invalid YouTube URL.");
        assert_eq!(err("https://www.youtube.com/playlist?list=1"), "Only single YouTube videos are supported.");
        assert_eq!(err("https://www.deezer.com/album/1"), "Only single Deezer tracks are supported.");
        assert_eq!(err("https://example.com/x"), "Only YouTube videos and Deezer tracks are supported.");
        assert_eq!(err("not a url"), "Invalid URL");
        assert!(is_youtube("https://youtu.be/x") && is_youtube("https://www.youtube.com/watch?v=x") && !is_youtube("https://www.deezer.com/track/1") && !is_youtube("nope"));
        assert_eq!(unwrap_deezer_link("https://link.deezer.com/s?dest=https%3A%2F%2Fwww.deezer.com%2Ftrack%2F9"), "https://www.deezer.com/track/9");
        assert_eq!(unwrap_deezer_link("https://link.deezer.com/s?awf=A&dest=B"), "B");
        assert_eq!(unwrap_deezer_link("https://link.deezer.com/s"), "https://link.deezer.com/s");
    }

    #[test]
    fn yt_dlp_gets_the_ts_arguments() {
        let arguments = yt_dlp_arguments("/r/songrequests", "https://www.youtube.com/watch?v=x");
        assert_eq!(&arguments[..6], ["--extract-audio", "--audio-format", "mp3", "--audio-quality", "0", "--embed-metadata"]);
        assert_eq!(&arguments[arguments.len() - 3..], ["-o", "/r/songrequests/%(artist,creator,uploader)s - %(title).200B [%(id)s].%(ext)s", "https://www.youtube.com/watch?v=x"]);
        assert_eq!(arguments.len(), 17);
    }

    fn runner_creating(file: &'static str, calls: std::sync::Arc<Mutex<Vec<String>>>) -> crate::music::tools::Runner {
        std::sync::Arc::new(move |program, arguments| {
            let calls = calls.clone();
            Box::pin(async move {
                calls.lock().unwrap().push(format!("{program} {}", arguments.first().cloned().unwrap_or_default()));
                if program == "yt-dlp" { std::fs::write(song_request_path().join(file), "x").map_err(|e| e.to_string())?; Ok(String::new()) } else { Err(format!("{program} is not available")) }
            })
        })
    }

    #[tokio::test]
    async fn a_request_is_queued_downloaded_and_mapped_to_its_file() {
        let _serial = crate::music::tests::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let _sandbox = crate::music::tests::Sandbox::new();
        assert!(!add("https://youtu.be/abc", "viewer").await, "requests are off by default");
        state().song_request_enabled = true;
        let calls = std::sync::Arc::new(Mutex::new(Vec::new()));
        crate::music::tools::set_runner(Some(runner_creating("Artist - Song [abc].mp3", calls.clone())));
        assert!(add("https://youtu.be/abc", " viewer ").await);
        {
            let state = state();
            assert_eq!(state.requests.queue, vec!["https://www.youtube.com/watch?v=abc".to_owned()]);
            assert_eq!(state.requests.titles.get("Artist - Song [abc].mp3"), Some(&json!("https://www.youtube.com/watch?v=abc")));
            assert_eq!((state.requests.requesters["https://www.youtube.com/watch?v=abc"].clone(), state.requests.queries["https://www.youtube.com/watch?v=abc"].clone()), (json!("viewer"), json!("https://youtu.be/abc")));
        }
        assert!(!add("https://www.youtube.com/watch?v=abc&t=1", "other").await, "already queued");
        assert_eq!(calls.lock().unwrap().iter().filter(|call| call.starts_with("yt-dlp")).count(), 1);
        state().requests.blocklist.push("https://www.youtube.com/watch?v=blocked".into());
        assert!(!add("https://youtu.be/blocked", "x").await && is_blocked("https://youtu.be/blocked") && is_already_present("https://youtu.be/abc"));
        assert!(!add("https://example.com/x", "x").await);
        crate::music::tools::set_runner(None);
    }

    #[tokio::test]
    async fn a_failed_download_leaves_nothing_in_the_queue() {
        let _serial = crate::music::tests::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let _sandbox = crate::music::tests::Sandbox::new();
        state().song_request_enabled = true;
        // Deezer goes through streamrip, which is not there.
        assert!(!add("https://www.deezer.com/track/77", "viewer").await);
        let state = state();
        assert!(state.requests.queue.is_empty() && state.requests.requesters.is_empty() && state.requests.queries.is_empty());
    }

    #[tokio::test]
    async fn removing_a_pending_request_deletes_its_file_only() {
        let _serial = crate::music::tests::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let sandbox = crate::music::tests::Sandbox::new();
        let directory = song_request_path();
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("a.mp3"), "x").unwrap();
        std::fs::write(directory.join("b.mp3"), "x").unwrap();
        {
            let mut state = state();
            state.requests.queue = vec!["ua".into(), "ub".into(), "uc".into()];
            state.requests.current_index = 1;
            state.requests.titles.insert("a.mp3".into(), json!("ua"));
            state.requests.titles.insert("b.mp3".into(), json!("ub"));
            state.requests.queries.insert("ub".into(), json!("https://youtu.be/b"));
        }
        assert_eq!(remove(&Value::Null, &Value::Null, Some(0.0)).await.unwrap_err(), "song request not found", "the playing request is not pending");
        assert_eq!(remove(&json!("ua"), &Value::Null, None).await.unwrap_err(), "song request not found");
        assert_eq!(remove(&Value::Null, &Value::Null, Some(9.0)).await.unwrap_err(), "song request not found");
        assert_eq!(remove(&Value::Null, &json!("https://youtu.be/b"), None).await.unwrap(), json!({"removed": true, "id": "ub", "index": 1, "url": "ub", "query": "https://youtu.be/b"}));
        assert!(!directory.join("b.mp3").exists() && directory.join("a.mp3").exists());
        { let state = state(); assert_eq!((state.requests.queue.clone(), state.requests.titles.contains_key("b.mp3")), (vec!["ua".to_owned(), "uc".to_owned()], false)); }
        drop(sandbox);
    }

    #[tokio::test]
    async fn a_finished_song_deletes_its_file_and_advances_the_queue() {
        let _serial = crate::music::tests::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let _sandbox = crate::music::tests::Sandbox::new();
        let directory = song_request_path();
        std::fs::create_dir_all(&directory).unwrap();
        let played = directory.join("done.mp3").to_string_lossy().into_owned();
        std::fs::write(&played, "x").unwrap();
        let fake = crate::music::tests::fake_mpv(json!({"path": played, "playlist": []}), vec![]);
        crate::music::mpv::install_dummy_player();
        {
            let mut state = state();
            state.song_request_enabled = true;
            state.requests.queue = vec!["u1".into(), "u2".into()];
            state.requests.titles.insert("done.mp3".into(), json!("u1"));
            state.requests.requesters.insert("u1".into(), json!("viewer"));
        }
        on_song_finished().await;
        assert!(!Path::new(&played).exists());
        let state = state();
        assert_eq!((state.requests.current_index, state.requests.busy, state.requests.titles.is_empty(), state.requests.requesters.is_empty()), (1, false, true, true));
        drop(state);
        drop(fake);
    }
}
