//! The overlay folder (`streambot-overlays`) as the panel edits it (TS OverlayManagementHelper and
//! `api/Overlay/Overlay*Api`): any file, listed with size and modification time.
use crate::{abstracts::api::{api_error, Api, ApiFuture, FnApi, UploadedFile}, internal::log, config::{file::config_root, managed::{write_atomic, write_atomic_bytes}}, macros::template::to_js_string, server::{apis::register, registry}};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Value};
use std::{fs, path::{Path, PathBuf}};

type Result<T> = std::result::Result<T, String>;

pub fn root() -> PathBuf { config_root().join("streambot-overlays") }

/// TS `normalizeInputPath`.
fn normalize(input: &str) -> String { input.replace('\\', "/").trim_start_matches('/').trim().to_owned() }

/// The absolute path of `input` below `root`; `..` may not leave it.
fn resolve(root: &Path, input: &str) -> Result<PathBuf> {
    let mut path = root.to_path_buf();
    for part in normalize(input).split('/') {
        match part {
            "" | "." => {}
            ".." => { if path == root { return Err("path must stay inside overlays directory".into()); } path.pop(); }
            other => path.push(other),
        }
    }
    Ok(path)
}

fn relative(root: &Path, path: &Path) -> String { path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/") }

fn modified(metadata: &fs::Metadata) -> String {
    metadata.modified().map(|time| DateTime::<Utc>::from(time).to_rfc3339_opts(SecondsFormat::Millis, true)).unwrap_or_default()
}

fn io(error: std::io::Error) -> String { error.to_string() }

/// Folders first, then by name; creates the folder when it does not exist yet.
pub fn list_in(root: &Path, input: &str) -> Result<Vec<Value>> {
    let directory = resolve(root, input)?;
    if !directory.exists() { fs::create_dir_all(&directory).map_err(io)?; }
    if !directory.is_dir() { return Err("overlay path must be a folder".into()); }
    let mut entries = Vec::new();
    for entry in fs::read_dir(&directory).map_err(io)? {
        let entry = entry.map_err(io)?;
        let metadata = fs::metadata(entry.path()).map_err(io)?;
        let mut item = json!({"name": entry.file_name().to_string_lossy(), "path": relative(root, &entry.path()), "type": if metadata.is_dir() { "folder" } else { "file" }});
        if metadata.is_file() { item["size"] = json!(metadata.len()); }
        item["modified"] = json!(modified(&metadata));
        entries.push(item);
    }
    entries.sort_by(|a, b| {
        let key = |item: &Value| (item["type"] != "folder", item["name"].as_str().unwrap_or("").to_lowercase(), item["name"].as_str().unwrap_or("").to_owned());
        key(a).cmp(&key(b))
    });
    Ok(entries)
}

pub fn create_folder_in(root: &Path, input: &str, name: Option<&str>) -> Result<Value> {
    let folder = match name.filter(|name| !name.is_empty()) {
        Some(name) => format!("{}/{}", normalize(input), normalize(name)),
        None => normalize(input),
    };
    if normalize(&folder).is_empty() { return Err("folder path missing".into()); }
    let target = resolve(root, &folder)?;
    if target.exists() { return Err("folder already exists".into()); }
    fs::create_dir_all(&target).map_err(io)?;
    Ok(json!({"path": relative(root, &target)}))
}

pub fn delete_in(root: &Path, input: &str) -> Result<Value> {
    if input.is_empty() { return Err("path missing".into()); }
    let target = resolve(root, input)?;
    if !target.exists() { return Err("overlay not found".into()); }
    if target.is_dir() { fs::remove_dir_all(&target) } else { fs::remove_file(&target) }.map_err(io)?;
    Ok(json!({"path": relative(root, &target)}))
}

pub fn move_in(root: &Path, source: &str, target: &str) -> Result<Value> {
    if source.is_empty() { return Err("source missing".into()); }
    if target.is_empty() { return Err("target missing".into()); }
    let (from, to) = (resolve(root, source)?, resolve(root, target)?);
    if !from.exists() { return Err("source overlay not found".into()); }
    if to.exists() { return Err("target already exists".into()); }
    if let Some(parent) = to.parent() { fs::create_dir_all(parent).map_err(io)?; }
    fs::rename(&from, &to).map_err(io)?;
    Ok(json!({"source": relative(root, &from), "target": relative(root, &to)}))
}

pub fn edit_in(root: &Path, input: &str, content: &str) -> Result<Value> {
    if input.is_empty() { return Err("path missing".into()); }
    let target = resolve(root, input)?;
    if target.is_dir() { return Err("overlay path must be a file".into()); }
    write_atomic(&target, content).map_err(|error| error.to_string())?;
    let metadata = fs::metadata(&target).map_err(io)?;
    Ok(json!({"path": relative(root, &target), "size": metadata.len(), "modified": modified(&metadata), "created": true}))
}

pub fn read_in(root: &Path, input: &str) -> Result<Value> {
    if input.is_empty() { return Err("path missing".into()); }
    let target = resolve(root, input)?;
    if !target.exists() { return Err("overlay file not found".into()); }
    let metadata = fs::metadata(&target).map_err(io)?;
    if !metadata.is_file() { return Err("overlay path must be a file".into()); }
    Ok(json!({"path": relative(root, &target), "content": fs::read_to_string(&target).map_err(io)?, "size": metadata.len(), "modified": modified(&metadata)}))
}

/// TS `addOverlayFilesFromUpload`: every file goes (by its base name) into `target`, replacing what is there.
/// Names that would not stay inside the overlay folder are skipped. Returns the paths relative to the root.
pub fn upload_in(root: &Path, files: Vec<(String, Vec<u8>)>, target: &str) -> Result<Vec<String>> {
    if files.is_empty() { return Err("no files uploaded".into()); }
    let directory = resolve(root, target)?;
    fs::create_dir_all(&directory).map_err(io)?;
    let mut added = Vec::new();
    for (original, data) in files {
        let name = if original.is_empty() { "upload.bin".to_owned() } else { original.replace('\\', "/").rsplit('/').next().unwrap_or_default().to_owned() };
        if matches!(name.as_str(), "" | "." | "..") { log::warn(&format!("invalid overlay upload target skipped: {name}")); continue; }
        let path = directory.join(&name);
        write_atomic_bytes(&path, &data).map_err(|error| error.to_string())?;
        added.push(relative(root, &path));
    }
    Ok(added)
}

/// `overlay/upload` and its historic alias `overlays/upload`: a multipart POST. TS answered with the bare
/// body (`res.status(..).json(result.data)`), so the reply is raw, and errors are `{error: true, message}`.
struct UploadApi(&'static str);

impl Api for UploadApi {
    fn rest_endpoint(&self) -> Option<&str> { Some(self.0) }
    fn rest_post(&self) -> bool { true }
    fn raw_response(&self) -> bool { true }
    fn handle(&self, _data: Value) -> ApiFuture<'_> { Box::pin(async { json!({"error": true, "message": "expected multipart/form-data"}) }) }
    fn handle_upload(&self, data: Value, files: Vec<UploadedFile>) -> ApiFuture<'_> {
        Box::pin(async move {
            let target = ["path", "target_path", "targetPath"].iter().find_map(|key| data.get(*key).filter(|value| !value.is_null())).map(to_js_string).unwrap_or_default();
            let files = files.into_iter().map(|file| (file.file_name.unwrap_or_default(), file.data)).collect();
            let uploaded = tokio::task::spawn_blocking(move || upload_in(&root(), files, &target)).await.unwrap_or_else(|_| Err("upload failed".into()));
            match uploaded {
                Ok(added) => { emit_update(); json!({"status": "okay", "added": added}) }
                Err(message) => json!({"error": true, "message": if message.is_empty() { "upload failed".to_owned() } else { message }}),
            }
        })
    }
}

/// `notify_overlays_update` after a change.
pub fn emit_update() {
    // TS `setOverlayCacheRebuildHandler`: every change of the overlay files rescans the templates.
    crate::internal::runtime::spawn(super::dynamic_data::refresh());
    match list_in(&root(), "") {
        Ok(files) => registry::notify("notify_overlays_update", json!({"files": files})),
        Err(error) => crate::internal::log::warn(&format!("overlay list failed: {error}")),
    }
}

/// Runs the file work off the async threads, announces the change and shapes the answer.
async fn changed(work: impl FnOnce(&Path) -> Result<Value> + Send + 'static, failure: &'static str) -> Value {
    let result = tokio::task::spawn_blocking(move || work(&root())).await.unwrap_or_else(|_| Err(failure.to_owned()));
    match result {
        Ok(mut value) => {
            emit_update();
            if let Some(map) = value.as_object_mut() { map.shift_insert(0, "status".into(), json!("okay")); }
            value
        }
        Err(error) => api_error(if error.is_empty() { failure.to_owned() } else { error }),
    }
}

fn field(data: &Value, key: &str) -> String { data.get(key).filter(|v| !v.is_null()).map(to_js_string).unwrap_or_default() }

pub fn register_apis() -> std::result::Result<(), String> {
    register(UploadApi("overlay/upload"))?;
    register(UploadApi("overlays/upload"))?;
    register(FnApi::post("overlay/list", "overlay_list", |data| async move {
        let path = field(&data, "path");
        let listed = { let path = path.clone(); tokio::task::spawn_blocking(move || list_in(&root(), &path)).await.unwrap_or_else(|_| Err("list failed".into())) };
        match listed { Ok(files) => json!({"path": path, "files": files}), Err(error) => api_error(error) }
    }))?;
    register(FnApi::post("overlay/read", "overlay_read", |data| async move {
        let path = field(&data, "path");
        match tokio::task::spawn_blocking(move || read_in(&root(), &path)).await.unwrap_or_else(|_| Err("read failed".into())) {
            Ok(mut value) => { value.as_object_mut().unwrap().shift_insert(0, "status".into(), json!("okay")); value }
            Err(error) => api_error(error),
        }
    }))?;
    register(FnApi::post("overlay/edit", "overlay_edit", |data| async move {
        let (path, content) = (field(&data, "path"), field(&data, "content"));
        changed(move |root| edit_in(root, &path, &content), "edit failed").await
    }))?;
    register(FnApi::post("overlay/delete", "overlay_delete", |data| async move {
        let path = field(&data, "path");
        changed(move |root| delete_in(root, &path), "delete failed").await
    }))?;
    register(FnApi::post("overlay/move", "overlay_move", |data| async move {
        let (source, target) = (field(&data, "source"), field(&data, "target"));
        changed(move |root| move_in(root, &source, &target), "move failed").await
    }))?;
    register(FnApi::post("overlay/create_folder", "overlay_create_folder", |data| async move {
        let (path, name) = (field(&data, "path"), field(&data, "name"));
        let value = changed(move |root| create_folder_in(root, &path, Some(&name)), "create folder failed").await;
        // This API answered without a status field.
        match value { Value::Object(mut map) if map.get("status") == Some(&json!("okay")) => { map.shift_remove("status"); Value::Object(map) } other => other }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> PathBuf {
        let root = std::env::temp_dir().join(format!("streambot-overlay-files-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn uploads_land_by_base_name_inside_the_folder() {
        let root = temp();
        assert_eq!(upload_in(&root, vec![], "").unwrap_err(), "no files uploaded");
        let added = upload_in(&root, vec![("../evil/a.css".into(), b"a".to_vec()), ("b.js".into(), b"b".to_vec()), ("..".into(), b"x".to_vec()), (String::new(), b"z".to_vec())], "\\skin//one").unwrap();
        assert_eq!(added, ["skin/one/a.css", "skin/one/b.js", "skin/one/upload.bin"]);
        assert_eq!(fs::read_to_string(root.join("skin/one/a.css")).unwrap(), "a");
        upload_in(&root, vec![("a.css".into(), b"new".to_vec())], "skin/one").unwrap();
        assert_eq!(fs::read_to_string(root.join("skin/one/a.css")).unwrap(), "new");
        assert_eq!(upload_in(&root, vec![("a".into(), vec![])], "../out").unwrap_err(), "path must stay inside overlays directory");
        assert!(!root.parent().unwrap().join("out").exists());
    }

    #[test]
    fn paths_cannot_leave_the_overlay_folder() {
        let root = Path::new("/r/overlays");
        assert_eq!(resolve(root, "\\a//b/./c.html").unwrap(), Path::new("/r/overlays/a/b/c.html"));
        assert_eq!(resolve(root, "a/../b").unwrap(), Path::new("/r/overlays/b"));
        assert!(resolve(root, "../x").is_err() && resolve(root, "a/../../x").is_err());
    }

    #[test]
    fn files_are_edited_listed_read_moved_and_deleted() {
        let root = temp();
        assert_eq!(list_in(&root, "").unwrap(), Vec::<Value>::new());
        let edited = edit_in(&root, "main/index.html", "<p>hi</p>").unwrap();
        assert_eq!((edited["path"].clone(), edited["size"].clone(), edited["created"].clone()), (json!("main/index.html"), json!(9), json!(true)));
        assert!(edited["modified"].as_str().unwrap().ends_with('Z'));
        edit_in(&root, "b.css", "a{}").unwrap();
        edit_in(&root, "A.css", "a{}").unwrap();
        let listed = list_in(&root, "").unwrap();
        assert_eq!(listed.iter().map(|e| e["name"].as_str().unwrap()).collect::<Vec<_>>(), ["main", "A.css", "b.css"], "folders first, then by name");
        assert!(listed[0].get("size").is_none() && listed[1]["size"] == 3);
        assert_eq!(read_in(&root, "main/index.html").unwrap()["content"], "<p>hi</p>");
        assert_eq!(read_in(&root, "main").unwrap_err(), "overlay path must be a file");
        assert_eq!(read_in(&root, "nope").unwrap_err(), "overlay file not found");
        assert_eq!(move_in(&root, "b.css", "styles/b.css").unwrap(), json!({"source": "b.css", "target": "styles/b.css"}));
        assert_eq!(move_in(&root, "A.css", "styles/b.css").unwrap_err(), "target already exists");
        assert_eq!(create_folder_in(&root, "styles", Some("deep")).unwrap(), json!({"path": "styles/deep"}));
        assert_eq!(create_folder_in(&root, "styles", Some("deep")).unwrap_err(), "folder already exists");
        assert_eq!(create_folder_in(&root, "", None).unwrap_err(), "folder path missing");
        assert_eq!(delete_in(&root, "styles").unwrap(), json!({"path": "styles"}));
        assert_eq!(delete_in(&root, "styles").unwrap_err(), "overlay not found");
        assert_eq!(edit_in(&root, "", "x").unwrap_err(), "path missing");
        assert!(edit_in(&root, "main", "x").is_err());
        fs::remove_dir_all(&root).unwrap();
    }
}
