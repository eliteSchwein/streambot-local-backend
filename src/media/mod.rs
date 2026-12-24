//! The media files (TS AssetManagementHelper, the `assets/media/*` APIs, the upload routes and the
//! asset watcher): list, create folder, move, delete and compress files below `assets/`, with the
//! compressed copies in `compressed_assets/` following along.
pub mod macro_task;
pub mod tune;

use crate::{abstracts::api::FnApi, config::{file::config_root, settings}, internal::{log, runtime}, macros::js, overlay::assets as configs, server::apis::register};
use anyhow::{anyhow, bail, Result};
use axum::{extract::{DefaultBodyLimit, Multipart}, response::{IntoResponse, Response}, routing::post, Json, Router};
use notify::{RecursiveMode, Watcher};
use serde_json::{json, Map, Value};
use std::{collections::BTreeSet, path::{Path, PathBuf}, sync::Mutex, time::Duration};

const MAX_UPLOAD_FILES: usize = 50;
const MAX_UPLOAD_FILE_BYTES: u64 = 1024 * 1024 * 1024;

pub fn assets_root() -> PathBuf { config_root().join("assets") }
pub fn compressed_root() -> PathBuf { config_root().join("compressed_assets") }

/// The two folders the operations work on; the tests use temp folders.
#[derive(Clone)]
struct Roots { assets: PathBuf, compressed: PathBuf }

impl Roots {
    fn real() -> Self { Self { assets: assets_root(), compressed: compressed_root() } }

    /// TS `resolveAssetPath`: a path inside the media folder, never outside of it.
    fn resolve(&self, input: &str) -> Result<PathBuf> { resolve_in(&self.assets, input).ok_or_else(|| anyhow!("path must stay inside assets directory")) }

    fn relative(&self, path: &Path) -> String { path.strip_prefix(&self.assets).map(|path| path.to_string_lossy().replace('\\', "/")).unwrap_or_default() }
}

/// `path` inside `root` (`..` may not climb out of it).
pub(crate) fn resolve_in(root: &Path, input: &str) -> Option<PathBuf> {
    let mut resolved = root.to_path_buf();
    for part in input.replace('\\', "/").split('/') {
        match part {
            "" | "." => {}
            ".." => { if resolved == root { return None; } resolved.pop(); }
            other => resolved.push(other),
        }
    }
    Some(resolved)
}

fn normalize_input(input: &str) -> String { input.replace('\\', "/").trim_start_matches('/').trim().to_owned() }

fn relative(path: &Path) -> String { Roots::real().relative(path) }

/// TS `emitAssetUpdate`: the configs read the media durations again, then everybody hears about it.
pub async fn emit_asset_update() {
    configs::load().await;
    configs::emit_update().await;
}

fn iso(time: std::io::Result<std::time::SystemTime>) -> Value {
    time.ok().map(|time| json!(chrono::DateTime::<chrono::Utc>::from(time).to_rfc3339_opts(chrono::SecondsFormat::Millis, true))).unwrap_or(Value::Null)
}

/// TS `listAssets`: folders first, then by name.
fn list_in(roots: &Roots, input: &str) -> Result<Vec<Value>> {
    let directory = roots.resolve(input)?;
    if !directory.exists() { bail!("asset path not found"); }
    if !directory.is_dir() { bail!("asset path must be a folder"); }

    let mut entries = Vec::new();
    for entry in std::fs::read_dir(&directory)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = std::fs::metadata(&path)?;
        let file_type = entry.file_type()?;
        let relative_path = roots.relative(&path);
        let mut item = Map::new();
        item.insert("name".into(), json!(entry.file_name().to_string_lossy()));
        item.insert("path".into(), json!(relative_path));
        item.insert("type".into(), json!(if file_type.is_dir() { "folder" } else { "file" }));
        if file_type.is_file() { item.insert("size".into(), json!(metadata.len())); }
        item.insert("modified".into(), iso(metadata.modified()));
        if file_type.is_file() { item.insert("asset".into(), tune::asset_file_in(&roots.compressed, &relative_path)); }
        entries.push(Value::Object(item));
    }
    entries.sort_by(|a, b| {
        let folder = |entry: &Value| entry["type"] == "folder";
        folder(b).cmp(&folder(a)).then_with(|| a["name"].as_str().unwrap_or_default().to_lowercase().cmp(&b["name"].as_str().unwrap_or_default().to_lowercase()))
    });
    Ok(entries)
}

fn create_folder_in(roots: &Roots, input: &str, name: Option<&str>) -> Result<Value> {
    let folder = match name.filter(|name| !name.is_empty()) {
        Some(name) => format!("{}/{}", normalize_input(input), normalize_input(name)),
        None => normalize_input(input),
    };
    if folder.trim_matches('/').is_empty() { bail!("folder path missing"); }
    let target = roots.resolve(&folder)?;
    if target.exists() { bail!("folder already exists"); }
    std::fs::create_dir_all(&target)?;
    Ok(json!({"path": roots.relative(&target)}))
}

fn remove_compressed_file(roots: &Roots, relative_path: &str) {
    let Some(compressed) = tune::compressed_relative(relative_path) else { return };
    let Some(path) = resolve_in(&roots.compressed, &compressed) else { return };
    if path.exists() {
        log::regular(&format!("delete compressed asset {compressed}"));
        let _ = std::fs::remove_file(path);
    }
}

fn delete_in(roots: &Roots, input: &str) -> Result<Value> {
    if input.is_empty() { bail!("path missing"); }
    let target = roots.resolve(input)?;
    if !target.exists() { bail!("asset not found"); }
    // The root itself is not an asset (TS would wipe the whole folder for "/").
    if target == roots.assets { bail!("the assets folder itself cannot be deleted"); }
    let relative_path = roots.relative(&target);
    if std::fs::metadata(&target)?.is_dir() {
        std::fs::remove_dir_all(&target)?;
        if let Some(compressed) = resolve_in(&roots.compressed, &relative_path).filter(|path| path.exists() && *path != roots.compressed) { let _ = std::fs::remove_dir_all(compressed); }
    } else {
        std::fs::remove_file(&target)?;
        remove_compressed_file(roots, &relative_path);
    }
    Ok(json!({"path": relative_path}))
}

fn delete_compressed_in(roots: &Roots, input: &str) -> Result<Value> {
    if input.is_empty() { bail!("path missing"); }
    let target = roots.resolve(input)?;
    if !target.exists() { bail!("asset not found"); }
    if std::fs::metadata(&target)?.is_dir() { bail!("compressed asset can only be deleted for files"); }
    let relative_path = roots.relative(&target);
    let Some(compressed) = tune::compressed_relative(&relative_path) else { bail!("asset type does not have a compressed version") };
    let Some(path) = resolve_in(&roots.compressed, &compressed) else { bail!("compressed path must stay inside compressed assets directory") };
    if !path.exists() { bail!("compressed asset not found"); }
    log::regular(&format!("delete compressed asset {compressed}"));
    std::fs::remove_file(path)?;
    Ok(json!({"path": relative_path, "compressed": compressed}))
}

/// The compressed copy moves with its original (folders move as they are).
fn move_compressed(roots: &Roots, source: &str, target: &str) {
    let source_relative = tune::compressed_relative(source).unwrap_or_else(|| source.to_owned());
    let target_relative = tune::compressed_relative(target).unwrap_or_else(|| target.to_owned());
    let (Some(from), Some(to)) = (resolve_in(&roots.compressed, &source_relative), resolve_in(&roots.compressed, &target_relative)) else { return };
    if !from.exists() || from == roots.compressed { return; }
    if let Some(parent) = to.parent() { let _ = std::fs::create_dir_all(parent); }
    if let Err(error) = std::fs::rename(&from, &to) { log::warn(&format!("moving the compressed asset failed: {error}")); }
}

fn move_in(roots: &Roots, source: &str, target: &str) -> Result<Value> {
    if source.is_empty() { bail!("source missing"); }
    if target.is_empty() { bail!("target missing"); }
    let (from, to) = (roots.resolve(source)?, roots.resolve(target)?);
    if !from.exists() { bail!("source asset not found"); }
    if to.exists() { bail!("target already exists"); }
    if from == roots.assets { bail!("the assets folder itself cannot be moved"); }
    if to.starts_with(&from) { bail!("a folder cannot be moved into itself"); }
    if let Some(parent) = to.parent() { std::fs::create_dir_all(parent)?; }
    std::fs::rename(&from, &to)?;
    let (source_relative, target_relative) = (roots.relative(&from), roots.relative(&to));
    move_compressed(roots, &source_relative, &target_relative);
    Ok(json!({"source": source_relative, "target": target_relative}))
}

pub async fn create_folder(input: &str, name: Option<&str>) -> Result<Value> { let result = create_folder_in(&Roots::real(), input, name)?; emit_asset_update().await; Ok(result) }
pub async fn delete_asset(input: &str) -> Result<Value> { let result = delete_in(&Roots::real(), input)?; emit_asset_update().await; Ok(result) }
pub async fn delete_compressed(input: &str) -> Result<Value> { let result = delete_compressed_in(&Roots::real(), input)?; emit_asset_update().await; Ok(result) }
pub async fn move_asset(source: &str, target: &str) -> Result<Value> { let result = move_in(&Roots::real(), source, target)?; emit_asset_update().await; Ok(result) }

pub async fn compress_asset(input: &str) -> Result<Value> {
    if input.is_empty() { bail!("path missing"); }
    let target = Roots::real().resolve(input)?;
    if !target.exists() { bail!("asset not found"); }
    if target.is_dir() { bail!("compress path must be a file"); }
    tune::compress_assets(true, Some(&target)).await;
    emit_asset_update().await;
    Ok(json!({"path": relative(&target)}))
}

// --- uploads ----------------------------------------------------------------------------------------------------

/// Compresses the uploads in the background when `auto_compress_upload` is on (TS `addAssetFilesFromUpload`).
fn auto_compress(targets: Vec<PathBuf>) {
    if !js::truthy(&settings::section("asset_tune")["auto_compress_upload"]) || targets.is_empty() { return; }
    runtime::spawn(async move {
        for target in targets {
            tune::compress_assets(false, Some(&target)).await;
            log::debug(&format!("auto compression finished for {}", relative(&target)));
        }
    });
}

/// A finished upload still in the temp folder: `(original file name, temp file)`.
struct Received { name: String, path: PathBuf }

/// Moves the received files into `target_path` below `assets/`; returns the relative paths added.
async fn store_uploads(files: &[Received], target_path: &str) -> Result<Vec<String>> {
    if files.is_empty() { bail!("no files uploaded"); }
    let directory = Roots::real().resolve(target_path)?;
    std::fs::create_dir_all(&directory)?;
    let (mut added, mut targets) = (Vec::new(), Vec::new());
    for file in files {
        let name = Path::new(if file.name.is_empty() { "upload.bin" } else { &file.name }).file_name().map(|name| name.to_string_lossy().into_owned());
        let Some(name) = name else { log::warn(&format!("invalid upload target skipped: {}", file.name)); continue };
        let target = directory.join(&name);
        if !target.starts_with(assets_root()) || target == assets_root() { log::warn(&format!("invalid upload target skipped: {name}")); continue; }
        // Same file system as the target (see `upload_scratch`): the file appears all at once.
        std::fs::rename(&file.path, &target)?;
        added.push(relative(&target));
        targets.push(target);
    }
    emit_asset_update().await;
    auto_compress(targets);
    Ok(added)
}

/// Uploads are written next to the library, not into `/tmp` (too small on a Raspberry Pi), so the final move is a rename.
fn upload_scratch() -> PathBuf { compressed_root().join(".uploads") }

/// Where an upload from elsewhere is written first, and how large it may be.
pub fn upload_folder() -> (PathBuf, u64) { (upload_scratch(), MAX_UPLOAD_FILE_BYTES) }

/// Moves a file from `upload_folder` to `path` in the library; returns its relative path.
pub async fn add_upload(path: &str, received: &Path) -> Result<String> {
    let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
    let added = store_uploads(&[Received { name: name.to_owned(), path: received.to_owned() }], folder).await?;
    added.into_iter().next().ok_or_else(|| anyhow!("invalid file name"))
}

async fn receive_uploads(mut multipart: Multipart) -> Result<(Vec<Received>, String)> {
    use tokio::io::AsyncWriteExt;
    let scratch = upload_scratch();
    std::fs::create_dir_all(&scratch)?;
    let mut files: Vec<Received> = Vec::new();
    let mut target_path = String::new();
    let mut priority = 0;
    let result: Result<()> = async {
        while let Some(mut field) = multipart.next_field().await.map_err(|error| anyhow!(error.to_string()))? {
            let name = field.name().unwrap_or_default().to_owned();
            let Some(file_name) = field.file_name().map(str::to_owned) else {
                // Text fields: the folder to upload into (the first of the three spellings wins, like `??`).
                let rank = ["path", "target_path", "targetPath"].iter().position(|key| *key == name);
                let text = field.text().await.map_err(|error| anyhow!(error.to_string()))?;
                if let Some(rank) = rank { if priority == 0 || rank + 1 < priority { target_path = text; priority = rank + 1; } }
                continue;
            };
            if files.len() >= MAX_UPLOAD_FILES { bail!("Too many files"); }
            let path = scratch.join(uuid::Uuid::new_v4().to_string());
            files.push(Received { name: file_name, path: path.clone() });
            let mut out = tokio::fs::File::create(&path).await?;
            let mut size = 0u64;
            while let Some(chunk) = field.chunk().await.map_err(|error| anyhow!(error.to_string()))? {
                size += chunk.len() as u64;
                if size > MAX_UPLOAD_FILE_BYTES { bail!("File too large"); }
                out.write_all(&chunk).await?;
            }
            out.flush().await?;
        }
        Ok(())
    }.await;
    match result {
        Ok(()) => Ok((files, target_path)),
        Err(error) => { for file in &files { let _ = std::fs::remove_file(&file.path); } Err(error) }
    }
}

/// `POST /api/assets/media/upload` and `/api/assets/upload`: multipart files, plus the folder as `path`.
async fn upload(multipart: Multipart) -> Response {
    let outcome = async {
        let (files, target_path) = receive_uploads(multipart).await?;
        let stored = store_uploads(&files, &target_path).await;
        for file in &files { let _ = std::fs::remove_file(&file.path); }
        let _ = std::fs::remove_dir(upload_scratch());
        stored
    }.await;
    // TS answers `res.json(...)`: the status is inside the body, the HTTP status stays 200.
    Json(match outcome {
        Ok(added) => json!({"data": {"status": "okay", "added": added}, "status": 200}),
        Err(error) => json!({"data": {"error": true, "message": error.to_string()}, "status": 400}),
    }).into_response()
}

pub fn routes() -> Router {
    Router::new()
        .route("/api/assets/media/upload", post(upload).layer(DefaultBodyLimit::disable()))
        .route("/api/assets/upload", post(upload).layer(DefaultBodyLimit::disable()))
}

// --- watcher ----------------------------------------------------------------------------------------------------

static WATCHER: Mutex<Option<notify::RecommendedWatcher>> = Mutex::new(None);

/// A compressed copy whose original is gone is removed (TS `cleanOrphanCompressedFile`).
fn clean_orphan_compressed(relative_path: &str) -> bool {
    if resolve_in(&assets_root(), relative_path).is_some_and(|path| path.exists()) { return false; }
    let Some(compressed) = tune::compressed_relative(relative_path) else { return false };
    let Some(path) = resolve_in(&compressed_root(), &compressed).filter(|path| path.exists()) else { return false };
    log::regular(&format!("delete orphan compressed asset {compressed}"));
    std::fs::remove_file(path).is_ok()
}

async fn handle_changes(paths: BTreeSet<String>) {
    for relative_path in paths {
        clean_orphan_compressed(&relative_path);
        let Some(path) = resolve_in(&assets_root(), &relative_path).filter(|path| path.is_file()) else { continue };
        if js::truthy(&settings::section("asset_tune")["auto_compress_upload"]) { tune::compress_assets(false, Some(&path)).await; }
    }
    emit_asset_update().await;
}

/// TS `initAssetWatcher`: changes below `assets/` clean up orphans, compress new files (when enabled) and announce the library.
pub fn init_watcher() {
    let (assets, compressed) = (assets_root(), compressed_root());
    for directory in [&assets, &compressed] { let _ = std::fs::create_dir_all(directory); }
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<String>();
    let root = assets.clone();
    let watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        let Ok(event) = event else { return };
        if !matches!(event.kind, notify::EventKind::Create(_) | notify::EventKind::Modify(_) | notify::EventKind::Remove(_)) { return; }
        for path in event.paths {
            if let Ok(relative_path) = path.strip_prefix(&root) { let _ = sender.send(relative_path.to_string_lossy().into_owned()); }
        }
    });
    match watcher {
        Ok(mut watcher) => {
            if let Err(error) = watcher.watch(&assets, RecursiveMode::Recursive) { log::warn(&format!("asset watcher failed: {error}")); return; }
            *WATCHER.lock().unwrap_or_else(|e| e.into_inner()) = Some(watcher);
        }
        Err(error) => { log::warn(&format!("asset watcher failed: {error}")); return; }
    }
    // One burst of events (an upload, a folder move) is handled once.
    runtime::spawn(async move {
        while let Some(first) = receiver.recv().await {
            let mut paths = BTreeSet::from([first]);
            loop {
                match tokio::time::timeout(Duration::from_millis(400), receiver.recv()).await {
                    Ok(Some(next)) => { paths.insert(next); }
                    _ => break,
                }
            }
            handle_changes(paths).await;
        }
    });
}

// --- APIs -------------------------------------------------------------------------------------------------------

fn text(data: &Value, key: &str) -> String { data.get(key).filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default() }

fn respond(result: Result<Value>, with_status: bool) -> Value {
    match result {
        Ok(mut value) => {
            if with_status { if let Some(map) = value.as_object_mut() { let mut ordered = Map::new(); ordered.insert("status".into(), json!("okay")); ordered.append(map); return Value::Object(ordered); } }
            value
        }
        Err(error) => json!({"error": error.to_string()}),
    }
}

pub fn register_apis() -> std::result::Result<(), String> {
    register(FnApi::post("assets/media/list", "media_list", |data| async move {
        let path = if data["path"].is_null() { Value::String(String::new()) } else { data["path"].clone() };
        respond(list_in(&Roots::real(), &js::to_string(&path)).map(|files| json!({"path": path, "files": files})), false)
    }))?;
    register(FnApi::post("assets/media/create_folder", "media_create_folder", |data| async move {
        respond(create_folder(&text(&data, "path"), data.get("name").filter(|v| js::truthy(v)).map(js::to_string).as_deref()).await, false)
    }))?;
    register(FnApi::post("assets/media/move", "media_move", |data| async move { respond(move_asset(&text(&data, "source"), &text(&data, "target")).await, true) }))?;
    register(FnApi::post("assets/media/delete", "media_delete", |data| async move { respond(delete_asset(&text(&data, "path")).await, true) }))?;
    register(FnApi::post("assets/media/compress", "media_compress", |data| async move { respond(compress_asset(&text(&data, "path")).await, true) }))?;
    register(FnApi::post("assets/media/delete-compressed", "media_delete_compressed", |data| async move { respond(delete_compressed(&text(&data, "path")).await, true) }))?;
    // The recovery page's "compress everything again" (REST only).
    register(FnApi::new(Some("recovery/compress_assets"), false, None, |_| async {
        tune::compress_assets(true, None).await;
        emit_asset_update().await;
        json!({"status": "okay"})
    }))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_stay_inside_their_root() {
        let root = Path::new("/r");
        assert_eq!(resolve_in(root, "a/../b"), Some(PathBuf::from("/r/b")));
        assert_eq!(resolve_in(root, "../x"), None);
        assert_eq!(resolve_in(root, ""), Some(PathBuf::from("/r")));
        assert_eq!(normalize_input("\\/a\\b "), "a/b");
    }

    #[test]
    fn a_successful_result_gets_its_status_first() {
        assert_eq!(serde_json::to_string(&respond(Ok(json!({"path": "a"})), true)).unwrap(), r#"{"status":"okay","path":"a"}"#);
        assert_eq!(respond(Err(anyhow!("nope")), true), json!({"error": "nope"}));
        assert_eq!(respond(Ok(json!({"path": "a"})), false), json!({"path": "a"}));
    }

    fn temp_roots() -> Roots {
        let base = std::env::temp_dir().join(format!("streambot-media-{}", uuid::Uuid::new_v4()));
        let roots = Roots { assets: base.join("assets"), compressed: base.join("compressed_assets") };
        std::fs::create_dir_all(&roots.assets).unwrap();
        std::fs::create_dir_all(&roots.compressed).unwrap();
        roots
    }

    fn put(root: &Path, relative: &str, content: &str) { let path = root.join(relative); std::fs::create_dir_all(path.parent().unwrap()).unwrap(); std::fs::write(path, content).unwrap(); }

    #[test]
    fn the_listing_has_folders_first_and_the_compressed_state() {
        let roots = temp_roots();
        put(&roots.assets, "b.mp4", "video");
        put(&roots.assets, "A.txt", "text");
        put(&roots.assets, "sub/x.png", "img");
        put(&roots.compressed, "b.webm", "small");
        let list = list_in(&roots, "").unwrap();
        let names: Vec<&str> = list.iter().map(|entry| entry["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["sub", "A.txt", "b.mp4"]);
        assert_eq!(list[0].get("size"), None);
        assert_eq!((list[1]["asset"].clone(), list[1]["size"].clone()), (json!("A.txt"), json!(4)));
        assert_eq!(list[2]["asset"], json!({"original": "b.mp4", "compressed": "compressed/b.webm"}));
        assert_eq!(list_in(&roots, "sub").unwrap()[0]["asset"], json!({"original": "sub/x.png", "compressed": null}));
        assert_eq!(list_in(&roots, "nope").unwrap_err().to_string(), "asset path not found");
        assert_eq!(list_in(&roots, "A.txt").unwrap_err().to_string(), "asset path must be a folder");
        assert_eq!(list_in(&roots, "../x").unwrap_err().to_string(), "path must stay inside assets directory");
        std::fs::remove_dir_all(roots.assets.parent().unwrap()).unwrap();
    }

    #[test]
    fn moving_and_deleting_take_the_compressed_copy_along() {
        let roots = temp_roots();
        put(&roots.assets, "clip.mp4", "v");
        put(&roots.compressed, "clip.webm", "c");
        put(&roots.assets, "dir/a.mp3", "a");
        put(&roots.compressed, "dir/a.opus", "a");

        assert_eq!(move_in(&roots, "clip.mp4", "videos/clip2.mp4").unwrap(), json!({"source": "clip.mp4", "target": "videos/clip2.mp4"}));
        assert!(roots.compressed.join("videos/clip2.webm").exists() && !roots.compressed.join("clip.webm").exists());
        assert_eq!(move_in(&roots, "videos", "dir/a.mp3").unwrap_err().to_string(), "target already exists");
        assert_eq!(move_in(&roots, "dir", "dir/inner").unwrap_err().to_string(), "a folder cannot be moved into itself");
        assert_eq!(move_in(&roots, "", "x").unwrap_err().to_string(), "source missing");
        assert_eq!(move_in(&roots, "nope", "x").unwrap_err().to_string(), "source asset not found");

        assert_eq!(delete_compressed_in(&roots, "videos/clip2.mp4").unwrap(), json!({"path": "videos/clip2.mp4", "compressed": "videos/clip2.webm"}));
        assert_eq!(delete_compressed_in(&roots, "videos/clip2.mp4").unwrap_err().to_string(), "compressed asset not found");
        assert_eq!(delete_compressed_in(&roots, "dir").unwrap_err().to_string(), "compressed asset can only be deleted for files");
        assert!(roots.assets.join("videos/clip2.mp4").exists());

        assert_eq!(delete_in(&roots, "dir/a.mp3").unwrap(), json!({"path": "dir/a.mp3"}));
        assert!(!roots.compressed.join("dir/a.opus").exists());
        put(&roots.compressed, "videos/old.webm", "x");
        delete_in(&roots, "videos").unwrap();
        assert!(!roots.assets.join("videos").exists() && !roots.compressed.join("videos").exists());
        assert_eq!(delete_in(&roots, "/").unwrap_err().to_string(), "the assets folder itself cannot be deleted");
        assert_eq!(delete_in(&roots, "").unwrap_err().to_string(), "path missing");
        assert!(roots.assets.exists());
        std::fs::remove_dir_all(roots.assets.parent().unwrap()).unwrap();
    }

    #[test]
    fn folders_are_created_below_the_media_root() {
        let roots = temp_roots();
        assert_eq!(create_folder_in(&roots, "a", Some("b")).unwrap(), json!({"path": "a/b"}));
        assert_eq!(create_folder_in(&roots, "\\x/y", None).unwrap(), json!({"path": "x/y"}));
        assert_eq!(create_folder_in(&roots, "a", Some("b")).unwrap_err().to_string(), "folder already exists");
        assert_eq!(create_folder_in(&roots, "", None).unwrap_err().to_string(), "folder path missing");
        assert_eq!(create_folder_in(&roots, "../x", None).unwrap_err().to_string(), "path must stay inside assets directory");
        std::fs::remove_dir_all(roots.assets.parent().unwrap()).unwrap();
    }
}
