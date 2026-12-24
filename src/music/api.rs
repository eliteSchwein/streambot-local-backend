//! The `music/*` endpoints (TS api/Music/*) and the playlist upload.
use super::{mpv, regular_music_files, song_request, status, sync};
use crate::{abstracts::api::FnApi, macros::js, server::apis::register};
use axum::{extract::{DefaultBodyLimit, Multipart}, response::{IntoResponse, Response}, routing::post, Json, Router};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

const MAX_UPLOAD_FILES: usize = 20;
const MAX_UPLOAD_FILE_BYTES: u64 = 500 * 1024 * 1024;
const WINDOW_BEFORE: usize = 5;
const WINDOW_SIZE: usize = WINDOW_BEFORE + 1 + 5;

fn okay() -> Value { json!({"status": "okay"}) }

/// `data?.enabled ?? data?.state`, `None` for both undefined (TS checks `=== undefined`, so `null` counts as given).
pub(crate) fn enabled_or_state(data: &Value) -> Option<Value> { data.get("enabled").or_else(|| data.get("state")).cloned() }

/// `Number(data?.<first> ?? data?.<second> ...)`: the chain ends in its last key, `undefined` (NaN) when that is missing, `null` (0) when it is null.
pub(crate) fn number_of(data: &Value, keys: &[&str]) -> f64 {
    match keys.iter().find_map(|key| data.get(*key).filter(|value| !value.is_null())).or_else(|| keys.last().and_then(|key| data.get(*key))) {
        Some(value) => js::to_number(value),
        None => f64::NAN,
    }
}

fn error_message(message: &str) -> Value { json!({"error": true, "message": message}) }

// --- the playlist listing -------------------------------------------------------------------------------------------

fn entry_path(entry: &Value) -> String { ["path", "filename"].iter().find_map(|key| entry.get(*key).and_then(Value::as_str)).unwrap_or_default().to_owned() }

fn search_text(entry: &Value) -> String {
    let path = entry_path(entry);
    let parts: Vec<String> = [entry["title"].as_str().map(str::to_owned), entry["filename"].as_str().map(str::to_owned), entry["path"].as_str().map(str::to_owned), Path::new(&path).file_name().map(|name| name.to_string_lossy().into_owned())]
        .into_iter().flatten().filter(|part| !part.is_empty()).collect();
    parts.join(" ").to_lowercase()
}

fn active_index(files: &[Value], current: Option<&str>) -> i64 {
    if let Some(index) = files.iter().position(|file| file["current"] == json!(true)) { return index as i64; }
    let Some(current) = current.filter(|path| !path.is_empty()) else { return -1 };
    files.iter().position(|file| { let path = entry_path(file); !path.is_empty() && (path == current || super::resolve(&path) == super::resolve(current)) }).map_or(-1, |index| index as i64)
}

/// `Math.max(0, Math.floor(Number(value)))`, the fallback when it is not a number.
fn parse_index(value: Option<&Value>, fallback: usize) -> usize {
    let parsed = js::to_number(value.unwrap_or(&Value::Null));
    if !parsed.is_finite() || value.is_none_or(Value::is_null) { return fallback; }
    parsed.floor().max(0.0) as usize
}

/// TS `MusicPlaylistListApi`: a window of the regular music files around the playing one, or everything.
pub fn playlist_list(data: &Value) -> Value {
    let music = status();
    let all = regular_music_files();
    let show_all = data["show_all"] == json!(true) || data["show_all"] == json!("true");
    let search = ["search", "filter", "query", "q"].iter().find_map(|key| data.get(*key).filter(|v| !v.is_null())).map(|value| js::to_string(value).trim().to_lowercase()).unwrap_or_default();
    let files: Vec<Value> = if search.chars().count() < 2 { all.clone() } else { all.iter().filter(|file| search_text(file).contains(&search)).cloned().collect() };
    let status_path = [&music["track"]["path"], &music["path"]].into_iter().find(|value| !value.is_null()).and_then(Value::as_str).map(str::to_owned);
    let full_index = active_index(&all, status_path.as_deref());
    let current = if full_index == -1 { status_path } else { Some(entry_path(&all[full_index as usize])) };
    let active = active_index(&files, current.as_deref());

    if show_all {
        return json!({"status": "okay", "files": files, "playlist_length": files.len(), "active_index": active, "active_full_index": full_index, "start_index": 0, "end_index": files.len(),
            "has_prev": false, "has_next": false, "show_all": true, "search": search});
    }
    let default_start = if search.chars().count() >= 2 || active == -1 { 0 } else { (active as usize).saturating_sub(WINDOW_BEFORE) };
    let start = parse_index(data.get("start_index").filter(|v| !v.is_null()).or_else(|| data.get("startIndex")), default_start);
    let end = files.len().min(start + WINDOW_SIZE);
    json!({"status": "okay", "files": files.get(start.min(end)..end).unwrap_or_default(), "playlist_length": files.len(), "active_index": active, "active_full_index": full_index,
        "start_index": start, "end_index": end, "window_size": WINDOW_SIZE, "has_prev": start > 0, "has_next": end < files.len(), "show_all": false, "search": search})
}

// --- the music folder -------------------------------------------------------------------------------------------------

/// TS `deleteRegularMusicFile`.
pub async fn delete_regular_file(filename: &str) -> Result<Value, String> {
    if filename.is_empty() { return Err("filename missing".into()); }
    let safe = super::file_name(filename);
    let target = super::regular_path().join(&safe);
    if !target.exists() { return Err("file not found".into()); }
    super::skip_if_current(&target, &safe).await;
    super::remove_from_playlist(&target.to_string_lossy()).await;
    let _ = std::fs::remove_file(&target);
    super::sleep(150).await;
    super::notify_playlist_update().await;
    sync().await;
    Ok(json!({"deleted": true, "filename": safe}))
}

/// TS `addRegularMusicFileFromUpload`, with the file already on disk at `received`.
async fn add_regular_file(name: &str, received: &Path) -> Result<Value, String> {
    let safe = super::file_name(name);
    if !super::is_music_file(&safe) { return Err("invalid music file".into()); }
    let directory = super::regular_path();
    std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    let target = directory.join(&safe);
    if std::fs::rename(received, &target).is_err() {
        std::fs::copy(received, &target).map_err(|error| error.to_string())?;
        let _ = std::fs::remove_file(received);
    }
    mpv::command(vec![json!("loadfile"), json!(target.to_string_lossy()), json!("append-play")]).await;
    super::sleep(150).await;
    super::notify_playlist_update().await;
    sync().await;
    Ok(json!({"added": true, "filename": safe}))
}

/// Where an upload from elsewhere is written first, and how large it may be.
pub fn upload_folder() -> (PathBuf, u64) { (super::regular_path().join(".uploads"), MAX_UPLOAD_FILE_BYTES) }

/// Adds a file from `upload_folder` to the music; answers its name as `path`.
pub async fn add_upload(name: &str, received: &Path) -> Result<Value, String> {
    let added = add_regular_file(name, received).await?;
    Ok(json!({"path": added["filename"]}))
}

struct Received { name: String, path: PathBuf }

/// Streams the allowed files into a scratch folder next to the music (a rename then costs nothing).
async fn receive(mut multipart: Multipart, scratch: &Path) -> Result<Vec<Received>, String> {
    use tokio::io::AsyncWriteExt;
    let mut files: Vec<Received> = Vec::new();
    let result: Result<(), String> = async {
        std::fs::create_dir_all(scratch).map_err(|error| error.to_string())?;
        while let Some(mut field) = multipart.next_field().await.map_err(|error| error.to_string())? {
            // multer's file filter drops other extensions without an error.
            let Some(name) = field.file_name().map(str::to_owned).filter(|name| super::is_music_file(name)) else { continue };
            if files.len() >= MAX_UPLOAD_FILES { return Err("Too many files".into()); }
            let path = scratch.join(uuid::Uuid::new_v4().to_string());
            files.push(Received { name, path: path.clone() });
            let mut out = tokio::fs::File::create(&path).await.map_err(|error| error.to_string())?;
            let mut size = 0u64;
            while let Some(chunk) = field.chunk().await.map_err(|error| error.to_string())? {
                size += chunk.len() as u64;
                if size > MAX_UPLOAD_FILE_BYTES { return Err("File too large".into()); }
                out.write_all(&chunk).await.map_err(|error| error.to_string())?;
            }
            out.flush().await.map_err(|error| error.to_string())?;
        }
        Ok(())
    }.await;
    match result {
        Ok(()) => Ok(files),
        Err(error) => { for file in &files { let _ = std::fs::remove_file(&file.path); } Err(error) }
    }
}

/// `POST /api/music/playlist/add`: the answer carries its status inside the body, the HTTP status stays 200.
async fn upload(multipart: Multipart) -> Response {
    let scratch = super::regular_path().join(".uploads");
    let outcome: Result<Vec<Value>, String> = async {
        let files = receive(multipart, &scratch).await?;
        if files.is_empty() { return Err("no valid music files uploaded".into()); }
        let mut added = Vec::new();
        for file in &files {
            match add_regular_file(&file.name, &file.path).await {
                Ok(value) => added.push(value),
                Err(error) => { for rest in &files { let _ = std::fs::remove_file(&rest.path); } let _ = std::fs::remove_dir(&scratch); return Err(error); }
            }
        }
        let _ = std::fs::remove_dir(&scratch);
        Ok(added)
    }.await;
    Json(match outcome {
        Ok(added) => json!({"data": {"status": "okay", "added": added}, "status": 200}),
        Err(message) => json!({"data": {"error": true, "message": message}, "status": 400}),
    }).into_response()
}

pub fn routes() -> Router { Router::new().route("/api/music/playlist/add", post(upload).layer(DefaultBodyLimit::disable())) }

// --- registration -----------------------------------------------------------------------------------------------------

pub fn register_apis() -> Result<(), String> {
    macro_rules! control { ($rest:literal, $ws:literal, $post:ident, $action:expr) => {
        register(FnApi::$post($rest, $ws, |_data| async move { $action.await; okay() }))?;
    }; }
    control!("music/back", "music_back", get, super::back());
    control!("music/next", "music_next", get, super::next());
    control!("music/pause", "music_pause", get, super::pause());
    control!("music/play", "music_play", get, super::play());
    control!("music/toggle_pause", "music_toggle_pause", get, super::toggle_pause());
    register(FnApi::get("music/show", "music_show", |_| async { super::show(); okay() }))?;
    register(FnApi::get("music/status", "music_status", |_| async { sync().await; status() }))?;
    register(FnApi::get("music/playlist", "music_playlist", |data| async move { playlist_list(&data) }))?;
    register(FnApi::get("music/song-requests", "music_song_requests", |_| async { song_request::update_payload() }))?;

    register(FnApi::post("music/delete", "music_delete", |data| async move {
        match super::delete_song(data["filename"].as_str().unwrap_or_default()).await {
            Ok(Value::Object(map)) => { let mut result = Map::from_iter([("status".to_owned(), json!("okay"))]); result.extend(map); Value::Object(result) }
            Ok(other) => other,
            Err(message) => error_message(&message),
        }
    }))?;
    register(FnApi::post("music/playlist/delete", "music_playlist_delete", |data| async move {
        match delete_regular_file(data["filename"].as_str().unwrap_or_default()).await {
            Ok(Value::Object(map)) => { let mut result = Map::from_iter([("status".to_owned(), json!("okay"))]); result.extend(map); Value::Object(result) }
            Ok(other) => other,
            Err(message) => error_message(&message),
        }
    }))?;
    register(FnApi::post("music/loop", "music_loop", |data| async move { match enabled_or_state(&data) { None => super::toggle_loop().await, Some(value) => super::set_loop(&value).await } okay() }))?;
    register(FnApi::post("music/loop_file", "music_loop_file", |data| async move { match enabled_or_state(&data) { None => super::toggle_loop_file().await, Some(value) => super::set_loop_file(&value).await } okay() }))?;
    register(FnApi::post("music/shuffle", "music_shuffle", |data| async move { match enabled_or_state(&data) { None => super::toggle_shuffle().await, Some(value) => super::set_shuffle(&value).await } okay() }))?;
    register(FnApi::post("music/play_song", "music_play_song", |data| async move {
        let options = if data.is_null() { json!({}) } else { data };
        let played = super::play_song(&options).await;
        json!({"status": if played { "okay" } else { "error" }})
    }))?;
    register(FnApi::post("music/volume", "music_volume", |data| async move {
        let volume = number_of(&data, &["volume", "value"]);
        if !volume.is_finite() { return json!({"status": "error", "message": "volume missing"}); }
        super::set_volume(volume.clamp(0.0, 100.0)).await;
        okay()
    }))?;
    register(FnApi::post("music/volume_relative", "music_volume_relative", |data| async move {
        let volume = number_of(&data, &["volume", "value", "delta"]);
        if !volume.is_finite() { return json!({"status": "error", "message": "volume missing"}); }
        super::set_relative_volume(volume).await;
        okay()
    }))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::music::tests::{Sandbox, SERIAL};

    #[test]
    fn the_listing_is_a_window_around_the_active_song_or_everything() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let sandbox = Sandbox::new();
        let names: Vec<String> = (0..30).map(|index| format!("song{index:02}.mp3")).collect();
        for name in &names { sandbox.music(name); }
        let mut sorted = regular_music_files();
        sorted.sort_by_key(|file| file["filename"].as_str().unwrap().to_owned());
        crate::music::state().status = json!({"track": {"path": sorted[12]["path"]}});
        let listing = playlist_list(&json!({}));
        let position = |value: &Value| value["files"].as_array().unwrap().len();
        // The window follows the directory order TS sees; what matters is its size and the flags.
        assert_eq!((listing["playlist_length"].clone(), position(&listing), listing["window_size"].clone(), listing["has_next"].clone(), listing["show_all"].clone()), (json!(30), 11, json!(11), json!(true), json!(false)));
        let active = listing["active_full_index"].as_i64().unwrap();
        assert!(active >= 0 && listing["start_index"] == json!((listing["active_index"].as_i64().unwrap() - 5).max(0)));
        let all = playlist_list(&json!({"show_all": "true"}));
        assert_eq!((all["files"].as_array().unwrap().len(), all["has_next"].clone(), all["show_all"].clone()), (30, json!(false), json!(true)));
        let found = playlist_list(&json!({"search": " SONG1 "}));
        assert_eq!((found["playlist_length"].clone(), found["start_index"].clone(), found["search"].clone()), (json!(10), json!(0), json!("song1")));
        let short = playlist_list(&json!({"q": "s"}));
        assert_eq!(short["playlist_length"], 30, "searches below two characters are ignored");
        let paged = playlist_list(&json!({"start_index": "25"}));
        assert_eq!((paged["files"].as_array().unwrap().len(), paged["end_index"].clone(), paged["has_prev"].clone()), (5, json!(30), json!(true)));
        assert_eq!(playlist_list(&json!({"start_index": 99}))["files"], json!([]));
    }

    #[test]
    fn toggles_are_told_apart_from_values() {
        assert_eq!((enabled_or_state(&json!({})), enabled_or_state(&json!({"state": false})), enabled_or_state(&json!({"enabled": null, "state": true}))), (None, Some(json!(false)), Some(Value::Null)));
        assert!(number_of(&json!({}), &["volume", "value"]).is_nan());
        assert_eq!((number_of(&json!({"value": "40"}), &["volume", "value"]), number_of(&json!({"volume": null, "delta": -5}), &["volume", "value", "delta"])), (40.0, -5.0));
    }

    #[tokio::test]
    async fn deleting_from_the_music_folder_removes_only_the_named_file() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let sandbox = Sandbox::new();
        let target = sandbox.music("Gone.mp3");
        let keep = sandbox.music("Keep.mp3");
        assert_eq!(delete_regular_file("../../Gone.mp3").await.unwrap(), json!({"deleted": true, "filename": "Gone.mp3"}));
        assert!(!Path::new(&target).exists() && Path::new(&keep).exists());
        assert_eq!(delete_regular_file("Gone.mp3").await.unwrap_err(), "file not found");
        assert_eq!(delete_regular_file("").await.unwrap_err(), "filename missing");
    }

    #[tokio::test]
    async fn an_uploaded_file_lands_in_the_music_folder_and_must_be_music() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let sandbox = Sandbox::new();
        let received = sandbox.root.join("incoming");
        std::fs::write(&received, "audio").unwrap();
        assert_eq!(add_regular_file("../x/New Song.mp3", &received).await.unwrap(), json!({"added": true, "filename": "New Song.mp3"}));
        assert_eq!(std::fs::read_to_string(sandbox.root.join("music/New Song.mp3")).unwrap(), "audio");
        std::fs::write(&received, "text").unwrap();
        assert_eq!(add_regular_file("notes.txt", &received).await.unwrap_err(), "invalid music file");
        assert!(!sandbox.root.join("music/notes.txt").exists());
    }
}
