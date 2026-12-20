//! Song requests (TS MusicHelper): viewers request a YouTube video or Deezer track, it is downloaded into
//! the request folder and queued behind mpv's playlist; a finished song deletes its file.
use super::{is_music_file, mpv, notify_playlist_update, playlist, playlist_item_path, song_request_path, state, sync};
use crate::{internal::log, macros::js, server::registry};
use serde_json::{json, Map, Value};
use std::path::Path;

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
}
