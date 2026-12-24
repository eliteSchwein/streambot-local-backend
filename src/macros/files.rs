//! Managing the macro files from the panel (TS MacroHelper: list/read/edit/delete/move/upload,
//! TS api/Macros/*). Every change reloads the macros and publishes `notify_macro_update`.
//! The text of a macro file is stored exactly as the editor sent it.
use super::{store, template::to_js_string};
use crate::{abstracts::api::{api_error, Api, ApiFuture, FnApi, UploadedFile}, config::{file::get_config_files, managed::{Folder, Spec}}, server::apis::register};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

const SPEC: Spec = Spec { folder: store::MACRO_FOLDER, label: "macro", extensions: &["yaml", "yml", "json"] };

fn folder() -> Folder { Folder::new(SPEC) }

/// The `name:` a macro file declares.
fn declared_name(path: &Path) -> Option<String> {
    Folder::parse(path, &std::fs::read_to_string(path).ok()?).ok()?.get("name")?.as_str().map(str::to_owned)
}

/// File system work off the async threads (PORTING.md rule 4).
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work).await.map_err(|error| anyhow!("file task failed: {error}"))?
}

fn cache_path(folder: &Folder, path: &Path) -> PathBuf { Path::new(store::MACRO_FOLDER).join(folder.relative(path)) }

/// Drops the cached copies of the macro files at `path` (a file, or a folder of them).
async fn forget(path: PathBuf) {
    let folder = folder();
    let files = if path.is_dir() { folder.walk(&path) } else { vec![path] };
    for file in files {
        if let Err(error) = get_config_files().invalidate(cache_path(&folder, &file)).await {
            crate::internal::log::warn(&format!("macro cache invalidation failed: {error}"));
        }
    }
}

/// TS `loadMacros()` after a change.
async fn reload() { store::load().await; }

pub async fn list(input: &str) -> Result<Value> {
    let input = input.to_owned();
    blocking(move || Ok(json!({"path": input, "files": folder().list(&input)?}))).await
}

pub async fn read(input: &str) -> Result<Value> {
    let input = input.to_owned();
    blocking(move || folder().read(&input, declared_name)).await
}

pub async fn edit(input: &str, content: &str) -> Result<Value> {
    let (input, content) = (input.to_owned(), content.to_owned());
    let path = blocking(move || folder().edit(&input, &content, declared_name)).await?;
    forget(path.clone()).await;
    reload().await;
    crate::events::spawn_update();
    Ok(json!({"path": folder().relative(&path)}))
}

pub async fn delete(input: &str) -> Result<Value> {
    let input = input.to_owned();
    let path = blocking(move || folder().resolve_existing(&input, declared_name)).await?;
    forget(path.clone()).await;
    let target = path.clone();
    blocking(move || if target.is_dir() { Ok(std::fs::remove_dir_all(&target)?) } else { Ok(std::fs::remove_file(&target)?) }).await?;
    reload().await;
    crate::events::spawn_update();
    Ok(json!({"path": folder().relative(&path)}))
}

pub async fn move_path(source: &str, target: &str) -> Result<Value> {
    let (from_input, to_input) = (source.to_owned(), target.to_owned());
    let (from, _) = blocking(move || folder().rename(&from_input, &to_input)).await?;
    forget(from).await;
    reload().await;
    crate::events::spawn_update();
    Ok(json!({"source": folder().normalize(source)?, "target": folder().normalize(target)?}))
}

pub fn create_folder(input: &str, name: &str) -> Result<Value> { folder().create_folder(input, name) }

/// TS `addMacroFilesFromUpload`: `(file name, bytes)` pairs, validated and saved as sent.
pub async fn upload(files: Vec<(String, Vec<u8>)>, target_path: &str) -> Result<Value> {
    let target_input = target_path.to_owned();
    let added = blocking(move || {
        let folder = folder();
        let target = folder.resolve(&target_input)?;
        std::fs::create_dir_all(&target)?;
        let mut added = Vec::new();
        for (original, bytes) in files {
            let (name, extension) = folder.upload_name(&original)?;
            let content = String::from_utf8_lossy(&bytes).into_owned();
            if content.trim().is_empty() { bail!("refusing to write empty macro: {original}"); }
            let path = target.join(&name);
            // Broken yaml/json uploads must not poison the macro folder.
            Folder::parse(&path, &content)?;
            crate::config::managed::write_atomic(&path, &content)?;
            added.push((path, json!({"name": name, "type": "file", "extension": extension})));
        }
        Ok(added)
    }).await;
    let added = added?;
    for (path, _) in &added { forget(path.clone()).await; }
    reload().await;
    let folder = folder();
    Ok(Value::Array(added.into_iter().map(|(path, entry)| {
        let mut ordered = Map::new();
        ordered.insert("name".into(), entry["name"].clone());
        ordered.insert("path".into(), json!(folder.relative(&path)));
        ordered.insert("type".into(), entry["type"].clone());
        ordered.insert("extension".into(), entry["extension"].clone());
        Value::Object(ordered)
    }).collect()))
}

/// The metadata fields of a `macro/metadata` request, applied to the macro file's mapping.
fn apply_metadata(fields: &mut Map<String, Value>, data: &Value) {
    if let Some(description) = data.get("description") {
        fields.insert("description".into(), json!(if description.is_null() { String::new() } else { to_js_string(description) }));
    }
    if data.get("hide_from_cloud").is_some() || data.get("hideFromCloud").is_some() {
        let hidden = data.get("hide_from_cloud") == Some(&Value::Bool(true)) || data.get("hideFromCloud") == Some(&Value::Bool(true));
        fields.insert("hide_from_cloud".into(), Value::Bool(hidden));
        fields.shift_remove("hideFromCloud");
    }
}

/// `macro/metadata`: changes `description` / `hide_from_cloud` in the file and answers the macro.
pub async fn metadata(data: &Value) -> Result<Value> {
    let text = |keys: &[&str]| keys.iter().find_map(|key| data.get(*key).filter(|value| !value.is_null())).map(to_js_string).unwrap_or_default().trim().to_owned();
    let macro_name = text(&["path", "file", "name"]);
    if macro_name.is_empty() { bail!("macro path or name is required"); }
    if store::get_or_load(&macro_name).await.is_none() { bail!("macro not found"); }
    let raw = read(&macro_name).await?;
    let relative = raw["path"].as_str().unwrap_or_default().to_owned();
    let json_file = Folder::is_json(Path::new(&relative));
    let mut config = Folder::parse(Path::new(&relative), raw["content"].as_str().unwrap_or_default())?;
    let Some(fields) = config.as_object_mut() else { bail!("invalid macro config") };
    apply_metadata(fields, data);
    let name = fields.get("name").filter(|name| !name.is_null()).map(to_js_string).unwrap_or(macro_name);
    let content = if json_file { format!("{}\n", serde_json::to_string_pretty(&config)?) } else { serde_saphyr::to_string(&config)? };
    edit(&relative, &content).await?;
    Ok(json!({"macro": store::get_or_load(&name).await}))
}

/// `{status: "okay", ...result}` or `{error}`.
fn okay(result: Result<Value>) -> Value {
    match result {
        Ok(Value::Object(fields)) => { let mut response = Map::new(); response.insert("status".into(), json!("okay")); response.extend(fields); Value::Object(response) }
        Ok(other) => json!({"status": "okay", "result": other}),
        Err(error) => api_error(error),
    }
}

/// `data.path ?? data.file ?? data.name`.
fn path_of(data: &Value) -> String {
    ["path", "file", "name"].iter().find_map(|key| data.get(*key).filter(|value| !value.is_null())).map(to_js_string).unwrap_or_default()
}

fn field(data: &Value, key: &str) -> String { data.get(key).filter(|value| !value.is_null()).map(to_js_string).unwrap_or_default() }

/// `macro/upload`: a multipart POST (no WebSocket method).
struct UploadApi;

impl Api for UploadApi {
    fn rest_endpoint(&self) -> Option<&str> { Some("macro/upload") }
    fn rest_post(&self) -> bool { true }
    fn handle(&self, _data: Value) -> ApiFuture<'_> { Box::pin(async { api_error("expected multipart/form-data") }) }
    fn handle_upload(&self, data: Value, files: Vec<UploadedFile>) -> ApiFuture<'_> {
        Box::pin(async move {
            let target = ["path", "target_path", "targetPath"].iter().find_map(|key| data.get(*key).filter(|value| !value.is_null())).map(to_js_string).unwrap_or_default();
            let files = files.into_iter().map(|file| (file.file_name.unwrap_or_else(|| "macro.yaml".into()), file.data)).collect();
            match upload(files, &target).await {
                Ok(added) => json!({"status": "okay", "added": added}),
                Err(error) => json!({"error": true, "message": error.to_string()}),
            }
        })
    }
}

pub fn register_apis() -> std::result::Result<(), String> {
    register(FnApi::post("macro/list", "macro_list", |data| async move {
        match list(&field(&data, "path")).await { Ok(listing) => listing, Err(error) => api_error(error) }
    }))?;
    register(FnApi::post("macro/read", "macro_read", |data| async move { okay(read(&path_of(&data)).await) }))?;
    register(FnApi::post("macro/edit", "macro_edit", |data| async move { okay(edit(&path_of(&data), &field(&data, "content")).await) }))?;
    register(FnApi::post("macro/delete", "macro_delete", |data| async move { okay(delete(&path_of(&data)).await) }))?;
    register(FnApi::post("macro/move", "macro_move", |data| async move { okay(move_path(&field(&data, "source"), &field(&data, "target")).await) }))?;
    register(FnApi::post("macro/exists", "macro_exists", |data| async move {
        let name = field(&data, "name").trim().to_owned();
        if name.is_empty() { return api_error("macro name is required"); }
        let exists = store::is_present(&name) || store::find_file(&name).await.is_some();
        json!({"name": name, "exists": exists})
    }))?;
    register(FnApi::post("macro/create_folder", "macro_create_folder", |data| async move {
        match create_folder(&field(&data, "path"), &field(&data, "name")) { Ok(created) => created, Err(error) => api_error(error) }
    }))?;
    register(FnApi::post("macro/metadata", "macro_metadata", |data| async move { okay(metadata(&data).await) }))?;
    register(UploadApi)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_changes_only_what_was_sent() {
        let mut fields = json!({"name": "m", "description": "old", "hideFromCloud": true, "tasks": []}).as_object().unwrap().clone();
        apply_metadata(&mut fields, &json!({"description": 5}));
        assert_eq!((fields["description"].clone(), fields["hideFromCloud"].clone()), (json!("5"), json!(true)));
        apply_metadata(&mut fields, &json!({"hide_from_cloud": false}));
        assert_eq!((fields["hide_from_cloud"].clone(), fields.get("hideFromCloud")), (json!(false), None));
        apply_metadata(&mut fields, &json!({"description": null, "hideFromCloud": true}));
        assert_eq!((fields["description"].clone(), fields["hide_from_cloud"].clone()), (json!(""), json!(true)));
    }

    #[test]
    fn paths_and_results() {
        assert_eq!(path_of(&json!({"file": "a", "name": "b"})), "a");
        assert_eq!(okay(Ok(json!({"path": "x"}))).to_string(), r#"{"status":"okay","path":"x"}"#);
        assert_eq!(okay(Err(anyhow!("nope"))), json!({"error": "nope"}));
    }
}
