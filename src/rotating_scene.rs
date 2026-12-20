//! Rotating scenes (TS RotateSceneHelper, `api/RotatingScene/*`, RotateSceneMacroTask,
//! RotatingSceneEvent): a list of OBS scenes the program switches through every `interval`
//! minutes. The definitions are files in `rotating_scenes/`.
//!
//! Deviations (TS never rotated past the first scene):
//! - TS kept the countdown in the timer `scene_rotation`, but nothing ever created that timer, so
//!   its callback, `setTimerTime` and `activateTimer` did nothing. `start` creates the timer here.
//! - `RotatingSceneEvent` compared the scene *name* of the event with the scene *uuid* the rotation
//!   had set, so the rotation's own switch stopped it again. The uuids are compared here.
//! - A scene that cannot be switched to in a later round is logged and the next round is still
//!   scheduled (TS lost the unhandled rejection and stopped advancing).
use crate::{
    abstracts::{api::{api_error, Api, ApiFuture, FnApi, UploadedFile}, macro_task::{MacroTask, TaskFuture, Variables}},
    config::managed::{write_atomic, Folder, Spec},
    internal::log,
    macros::{self, js},
    obs, overlay::timer,
    server::{apis::register, registry},
};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Map, Value};
use std::{path::Path, sync::{Arc, LazyLock, Mutex, MutexGuard}};

const SPEC: Spec = Spec { folder: "rotating_scenes", label: "rotating scene", extensions: &["yaml", "yml", "json"] };
const TIMER: &str = "scene_rotation";

#[cfg(not(test))]
fn folder() -> Folder { Folder::new(SPEC) }

/// Tests never see the real config: they work in one temp folder.
#[cfg(test)]
fn folder() -> Folder {
    static ROOT: LazyLock<std::path::PathBuf> = LazyLock::new(|| std::env::temp_dir().join(format!("streambot-rotating-scenes-test-{}", uuid::Uuid::new_v4())));
    Folder::at(ROOT.clone(), SPEC)
}

// ---- configs --------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
struct Scene { uuid: String, name: Option<Value> }

#[derive(Clone, Debug, PartialEq)]
struct Config { name: String, interval: f64, scenes: Vec<Scene>, file: String }

impl Config {
    fn to_json(&self) -> Value {
        let scenes: Vec<Value> = self.scenes.iter().map(|scene| {
            let mut item = Map::new();
            item.insert("sceneUuid".into(), json!(scene.uuid));
            if let Some(name) = &scene.name { item.insert("sceneName".into(), name.clone()); }
            Value::Object(item)
        }).collect();
        json!({"name": self.name, "interval": js::number(self.interval), "scenes": scenes, "file": self.file})
    }
}

/// TS `normalizeSceneItem`: a uuid string, or an object with a `sceneUuid`.
fn normalize_scene(scene: &Value) -> Option<Scene> {
    match scene {
        Value::String(text) => Some(text.trim()).filter(|text| !text.is_empty()).map(|text| Scene { uuid: text.to_owned(), name: None }),
        Value::Object(fields) => {
            let uuid = fields.get("sceneUuid").filter(|value| !value.is_null()).map(js::to_string).unwrap_or_default().trim().to_owned();
            (!uuid.is_empty()).then(|| Scene { uuid, name: fields.get("sceneName").cloned() })
        }
        _ => None,
    }
}

/// TS `normalizeRotateSceneConfig`; `file` is the path below the folder.
fn normalize(config: &Value, stem: &str, file: &str) -> Result<Config> {
    let name = config.get("name").filter(|value| !value.is_null()).map_or_else(|| stem.to_owned(), js::to_string).trim().to_owned();
    let interval = config.get("interval").filter(|value| !value.is_null()).map_or(1.0, js::to_number);
    let scenes = match config.get("scenes").filter(|value| !value.is_null()) {
        None => Vec::new(),
        Some(Value::Array(list)) => list.iter().filter_map(normalize_scene).collect(),
        Some(_) => bail!("rotating scene scenes must be a list"),
    };
    if name.is_empty() { bail!("rotating scene name is required"); }
    if !interval.is_finite() || interval <= 0.0 { bail!("rotating scene interval must be greater than 0"); }
    if scenes.is_empty() { bail!("rotating scene requires at least one sceneUuid"); }
    Ok(Config { name, interval, scenes, file: file.to_owned() })
}

fn stem_of(path: &Path) -> String { path.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default() }

/// Reads, parses and normalizes one file of the folder.
fn read_config(folder: &Folder, path: &Path) -> Result<Config> {
    let content = std::fs::read_to_string(path)?;
    normalize(&Folder::parse(path, &content)?, &stem_of(path), &folder.relative(path))
}

/// The name a valid file declares (for finding files by name).
fn declared_name(path: &Path) -> Option<String> { read_config(&folder(), path).ok().map(|config| config.name) }

// ---- state ----------------------------------------------------------------------------------

#[derive(Default)]
struct State {
    /// In load order; a later file with the same name replaces the earlier one in place.
    scenes: Vec<Config>,
    target_name: Option<String>,
    target_uuid: Option<String>,
    index: Option<usize>,
    /// Bumped by every start and stop, so a timer callback of an old rotation does nothing.
    generation: u64,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Default::default);

fn state() -> MutexGuard<'static, State> { STATE.lock().unwrap_or_else(|e| e.into_inner()) }

fn items_json(state: &State) -> Value {
    Value::Object(state.scenes.iter().map(|config| (config.name.clone(), config.to_json())).collect())
}

/// TS `getRotateScenes`.
pub fn items() -> Value { items_json(&state()) }

fn runtime_json(state: &State) -> Value {
    let mut runtime = Map::new();
    if let Some(name) = &state.target_name { runtime.insert("name".into(), json!(name)); }
    if let Some(uuid) = &state.target_uuid { runtime.insert("sceneUuid".into(), json!(uuid)); }
    if let Some(index) = state.index { runtime.insert("index".into(), json!(index)); }
    runtime.insert("active".into(), json!(state.target_name.is_some()));
    Value::Object(runtime)
}

/// TS `getRotateSceneRuntimeState`.
pub fn runtime_state() -> Value { runtime_json(&state()) }

fn notify_runtime() { registry::notify("notify_rotating_scene_runtime_update", runtime_state()); }

fn notify_update() { registry::notify("notify_rotating_scene_update", json!({"rotatingScenes": items()})); }

/// TS `loadRotateScenes`: reads every file of the folder.
pub fn load() {
    log::regular("load rotating scenes");
    let folder = folder();
    let _ = std::fs::create_dir_all(folder.root());
    let mut loaded: Vec<Config> = Vec::new();
    for path in folder.walk(folder.root()) {
        match read_config(&folder, &path) {
            Ok(config) => match loaded.iter_mut().find(|entry| entry.name == config.name) { Some(entry) => *entry = config, None => loaded.push(config) },
            Err(error) => log::warn(&format!("failed to load rotating scene file {}: {error:#}", path.display())),
        }
    }
    state().scenes = loaded;
    notify_update();
}

pub fn init() {
    load();
    macros::context::register("rotating_scenes", |_| template_scenes());
}

/// The `rotating_scenes` root of the template context: each rotation with its runtime state.
fn template_scenes() -> Value {
    let state = state();
    Value::Object(state.scenes.iter().map(|config| {
        let mut item = config.to_json();
        let current = state.target_name.as_deref() == Some(config.name.as_str());
        item["active"] = json!(current);
        if current {
            if let Some(uuid) = &state.target_uuid { item["current_scene_uuid"] = json!(uuid); }
            if let Some(index) = state.index { item["current_index"] = json!(index); }
        }
        (config.name.clone(), item)
    }).collect())
}

/// The cloud dashboard section.
pub fn dashboard() -> Value { json!({"items": items(), "runtime": runtime_state()}) }

/// A file changed: reload and tell the storage view. Tests skip the storage notice (it reads the real config).
fn changed() {
    load();
    #[cfg(not(test))]
    crate::system::storage::emit_update();
}

// ---- running --------------------------------------------------------------------------------

/// TS `stopRotateScene`.
pub fn stop() {
    {
        let mut state = state();
        if state.target_name.is_none() && state.target_uuid.is_none() { return; }
        log::regular("stopping rotating scene");
        state.target_name = None;
        state.target_uuid = None;
        state.index = None;
        state.generation += 1;
    }
    timer::deactivate(TIMER);
    timer::set_callback(TIMER, None);
    registry::notify("notify_visible_element", json!({"target": "rotating_scene", "state": false}));
    notify_runtime();
}

/// TS `RotatingSceneEvent`: a program scene change that is not the rotation's own ends the rotation.
pub fn program_scene_changed(scene_uuid: &str) {
    if state().target_uuid.as_deref() == Some(scene_uuid) { return; }
    stop();
}

/// TS `switchToRotateScene`. The target is set before the request, so the event OBS answers with is recognised.
async fn switch_to(scene: &Scene) -> Result<()> {
    state().target_uuid = Some(scene.uuid.clone());
    log::debug(&format!("rotate to scene {}", scene.name.as_ref().map_or_else(|| scene.uuid.clone(), js::to_string)));
    let result = obs::send("SetCurrentProgramScene", Some(json!({"sceneUuid": scene.uuid})), "default").await;
    notify_runtime();
    result.map(|_| ()).map_err(|error| anyhow!("{error}"))
}

/// Seconds of an interval in minutes (at least one).
fn interval_seconds(minutes: f64) -> i64 { ((minutes * 60.0).round() as i64).max(1) }

/// The timer callback: the next scene, then the countdown starts over.
fn advance(generation: u64, config: Arc<Config>) -> timer::Callback {
    Arc::new(move || {
        let config = config.clone();
        Box::pin(async move {
            let scene = {
                let mut state = state();
                if state.generation != generation || state.target_name.is_none() { return; }
                let mut index = state.index.unwrap_or(0) + 1;
                if index >= config.scenes.len() { index = 0; }
                state.index = Some(index);
                config.scenes[index].clone()
            };
            if let Err(error) = switch_to(&scene).await { log::warn(&format!("rotating scene {} failed to switch: {error:#}", config.name)); }
            if state().generation != generation { return; }
            timer::set_time(TIMER, interval_seconds(config.interval));
            timer::activate(TIMER);
        })
    })
}

/// TS `startRotateScene`: false when there is no such rotation or the first switch failed.
pub async fn start(name: &str) -> bool {
    if !state().scenes.iter().any(|config| config.name == name) { load(); }
    let Some(config) = state().scenes.iter().find(|config| config.name == name).cloned() else { return false };
    log::regular(&format!("start rotating scene {name}"));
    stop();
    let generation = {
        let mut state = state();
        state.generation += 1;
        state.target_name = Some(name.to_owned());
        state.index = Some(0);
        state.generation
    };
    registry::notify("notify_visible_element", json!({"target": "rotating_scene", "state": true}));
    if let Err(error) = switch_to(&config.scenes[0]).await {
        stop();
        log::warn(&format!("rotating scene {name} failed: {error:#}"));
        return false;
    }
    // A stop (or another start) while OBS switched: nothing to arm.
    if state().generation != generation { return false; }
    let seconds = interval_seconds(config.interval);
    timer::start_with_callback(&json!({"name": TIMER, "time": seconds, "unit": "seconds"}), Some(advance(generation, Arc::new(config))));
    true
}

// ---- files ----------------------------------------------------------------------------------

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work).await.map_err(|error| anyhow!("file task failed: {error}"))?
}

fn list_files(input: &str) -> Result<Value> { Ok(Value::Array(folder().list(input)?)) }

/// TS `editRotateSceneFile`: the content must be a valid rotation; an existing file is never emptied.
fn edit_file(input: &str, content: &str) -> Result<Value> {
    let folder = folder();
    let path = folder.resolve_editable(input, declared_name)?;
    if !folder.is_managed(&path) { bail!("rotating scene file must be .yaml, .yml or .json"); }
    if path.is_file() && content.trim().is_empty() { bail!("refusing to overwrite existing rotating scene with empty content"); }
    normalize(&Folder::parse(&path, content)?, &stem_of(&path), &folder.relative(&path))?;
    write_atomic(&path, content)?;
    changed();
    Ok(json!({"path": folder.relative(&path)}))
}

fn delete_file(input: &str) -> Result<Value> {
    let folder = folder();
    let path = folder.resolve_existing(input, declared_name)?;
    if path.is_dir() { std::fs::remove_dir_all(&path)?; } else { std::fs::remove_file(&path)?; }
    changed();
    Ok(json!({"path": folder.relative(&path)}))
}

fn move_file(source: &str, target: &str) -> Result<Value> {
    let folder = folder();
    folder.rename(source, target)?;
    changed();
    Ok(json!({"source": folder.normalize(source)?, "target": folder.normalize(target)?}))
}

/// TS `addRotateSceneFilesFromUpload`: each file must be new and valid.
fn add_uploads(files: Vec<(String, Vec<u8>)>, target: &str) -> Result<Value> {
    let folder = folder();
    let directory = folder.resolve(target)?;
    std::fs::create_dir_all(&directory)?;
    let mut added = Vec::new();
    for (original, data) in files {
        let name = crate::config::managed::sanitize_file_name(&original, "rotating_scene");
        let path = directory.join(&name);
        if !folder.is_managed(&path) { bail!("unsupported rotating scene file type: {name}"); }
        if path.exists() { bail!("rotating scene file already exists: {name}"); }
        let content = String::from_utf8_lossy(&data).into_owned();
        normalize(&Folder::parse(&path, &content)?, &stem_of(&path), &folder.relative(&path))?;
        write_atomic(&path, &content)?;
        added.push(json!({"name": name, "path": folder.relative(&path)}));
    }
    changed();
    Ok(Value::Array(added))
}

// ---- macro task -----------------------------------------------------------------------------

struct RotateSceneTask;
impl MacroTask for RotateSceneTask {
    fn channel(&self) -> &'static str { "rotate_scene" }
    fn handle<'a>(&'a self, method: &'a str, data: Value, _variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            match method {
                "start" => { start(&name_of(&data, &["name", "rotateScene", "rotatingScene"])).await; }
                "stop" => stop(),
                _ => {}
            }
            Ok(())
        })
    }
}

pub fn register_task() { macros::register_task(RotateSceneTask); }

// ---- APIs -----------------------------------------------------------------------------------

/// The first of `keys` that is set (`a ?? b ?? c`), as text.
fn name_of(data: &Value, keys: &[&str]) -> String {
    keys.iter().find_map(|key| data.get(*key).filter(|value| !value.is_null())).map(js::to_string).unwrap_or_default()
}

fn field(data: &Value, key: &str) -> String { name_of(data, &[key]) }

fn okay(result: Result<Value>) -> Value {
    match result {
        Ok(Value::Object(fields)) => { let mut response = Map::new(); response.insert("status".into(), json!("okay")); response.extend(fields); Value::Object(response) }
        Ok(other) => json!({"status": "okay", "result": other}),
        Err(error) => api_error(error),
    }
}

/// `rotating_scene/upload`: a multipart POST (no WebSocket method).
struct UploadApi;

impl Api for UploadApi {
    fn rest_endpoint(&self) -> Option<&str> { Some("rotating_scene/upload") }
    fn rest_post(&self) -> bool { true }
    fn handle(&self, _data: Value) -> ApiFuture<'_> { Box::pin(async { api_error("expected multipart/form-data") }) }
    fn handle_upload(&self, data: Value, files: Vec<UploadedFile>) -> ApiFuture<'_> {
        Box::pin(async move {
            let target = name_of(&data, &["path", "target_path", "targetPath"]);
            let files = files.into_iter().map(|file| (file.file_name.unwrap_or_else(|| "rotating_scene.yaml".into()), file.data)).collect();
            match blocking(move || add_uploads(files, &target)).await {
                Ok(added) => json!({"status": "okay", "added": added}),
                Err(error) => json!({"error": true, "message": error.to_string()}),
            }
        })
    }
}

pub fn register_apis() -> Result<(), String> {
    register(FnApi::post("rotating_scene/list", "rotating_scene_list", |data| async move {
        let path = data.get("path").filter(|value| !value.is_null()).cloned().unwrap_or_else(|| json!(""));
        let input = js::to_string(&path);
        match blocking(move || list_files(&input)).await { Ok(files) => json!({"path": path, "files": files}), Err(error) => api_error(error) }
    }))?;
    register(FnApi::post("rotating_scene/read", "rotating_scene_read", |data| async move {
        let input = name_of(&data, &["path", "file", "name"]);
        okay(blocking(move || folder().read(&input, declared_name)).await)
    }))?;
    register(FnApi::post("rotating_scene/edit", "rotating_scene_edit", |data| async move {
        let (input, content) = (name_of(&data, &["path", "file", "name"]), field(&data, "content"));
        okay(blocking(move || edit_file(&input, &content)).await)
    }))?;
    register(FnApi::post("rotating_scene/delete", "rotating_scene_delete", |data| async move {
        let input = name_of(&data, &["path", "file", "name"]);
        okay(blocking(move || delete_file(&input)).await)
    }))?;
    register(FnApi::post("rotating_scene/move", "rotating_scene_move", |data| async move {
        let (source, target) = (field(&data, "source"), field(&data, "target"));
        okay(blocking(move || move_file(&source, &target)).await)
    }))?;
    register(FnApi::post("rotating_scene/exists", "rotating_scene_exists", |data| async move {
        let name = field(&data, "name").trim().to_owned();
        if name.is_empty() { return api_error("rotating scene name is required"); }
        let present = {
            let name = name.clone();
            state().scenes.iter().any(|config| config.name == name) || blocking(move || { let folder = folder(); Ok(folder.resolve_existing(&name, declared_name).is_ok()) }).await.unwrap_or(false)
        };
        json!({"name": name, "exists": present})
    }))?;
    register(FnApi::post("rotating_scene/start", "rotating_scene_start", |data| async move {
        let started = start(&name_of(&data, &["name", "scene", "rotate_scene"])).await;
        json!({"status": if started { "okay" } else { "failed" }, "started": started})
    }))?;
    register(FnApi::post("rotating_scene/stop", "rotating_scene_stop", |_| async move { stop(); Value::Null }))?;
    register(FnApi::post("rotating_scene/status", "rotating_scene_status", |_| async move { json!({"status": "okay", "data": runtime_state()}) }))?;
    register(FnApi::post("rotating_scene/runtime", "rotating_scene_runtime", |data| async move {
        let method = name_of(&data, &["method", "action"]);
        match method.as_str() {
            "start" => { let started = start(&field(&data, "name")).await; json!({"status": started, "runtime": runtime_state()}) }
            "stop" => { stop(); json!({"status": "okay", "runtime": runtime_state()}) }
            _ => json!({"status": "okay", "runtime": runtime_state(), "rotatingScenes": items()}),
        }
    }))?;
    register(UploadApi)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The state and the test folder are shared, so these tests run one after another.
    static SERIAL: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(Default::default);

    fn reset() {
        let folder = folder();
        let _ = std::fs::remove_dir_all(folder.root());
        *state() = State::default();
    }

    const VALID: &str = "name: Main\ninterval: 2\nscenes:\n  - aaa\n  - sceneUuid: bbb\n    sceneName: B\n";

    #[test]
    fn the_tests_never_use_the_real_config() {
        assert!(folder().root().starts_with(std::env::temp_dir()));
    }

    #[test]
    fn configs_are_normalized_like_ts() {
        let config = normalize(&json!({"name": " Main ", "interval": "2", "scenes": [" a ", {"sceneUuid": "b", "sceneName": "B"}, {"sceneUuid": ""}, 5, ""]}), "stem", "x.yaml").unwrap();
        assert_eq!((config.name.as_str(), config.interval, config.scenes.len()), ("Main", 2.0, 2));
        assert_eq!(config.to_json()["scenes"], json!([{"sceneUuid": "a"}, {"sceneUuid": "b", "sceneName": "B"}]));
        assert_eq!(normalize(&json!({"scenes": ["a"]}), "stem", "x.yaml").unwrap().name, "stem");
        assert_eq!(normalize(&json!({"scenes": ["a"]}), "stem", "x.yaml").unwrap().interval, 1.0);
        assert_eq!(normalize(&json!({"name": " ", "scenes": ["a"]}), "stem", "f").unwrap_err().to_string(), "rotating scene name is required");
        assert_eq!(normalize(&json!({"interval": 0, "scenes": ["a"]}), "stem", "f").unwrap_err().to_string(), "rotating scene interval must be greater than 0");
        assert_eq!(normalize(&json!({"interval": "x", "scenes": ["a"]}), "stem", "f").unwrap_err().to_string(), "rotating scene interval must be greater than 0");
        assert_eq!(normalize(&json!({}), "stem", "f").unwrap_err().to_string(), "rotating scene requires at least one sceneUuid");
        assert!(normalize(&json!({"scenes": "abc"}), "stem", "f").is_err());
    }

    #[test]
    fn intervals_are_seconds_of_at_least_one() {
        assert_eq!((interval_seconds(1.0), interval_seconds(0.5), interval_seconds(0.001), interval_seconds(2.5)), (60, 30, 1, 150));
    }

    #[tokio::test]
    async fn files_are_validated_loaded_and_removed() {
        let _guard = SERIAL.lock().await;
        reset();
        assert_eq!(edit_file("bad", "name: x\n").unwrap_err().to_string(), "rotating scene requires at least one sceneUuid");
        assert!(!folder().root().join("bad.yaml").exists());
        assert_eq!(edit_file("main", VALID).unwrap(), json!({"path": "main.yaml"}));
        assert_eq!(std::fs::read_to_string(folder().root().join("main.yaml")).unwrap(), VALID);
        assert_eq!(items()["Main"]["scenes"][1], json!({"sceneUuid": "bbb", "sceneName": "B"}));
        assert_eq!(edit_file("Main", " ").unwrap_err().to_string(), "refusing to overwrite existing rotating scene with empty content");
        assert_eq!(edit_file("x.txt", VALID).unwrap_err().to_string(), "rotating scene file must be .yaml, .yml or .json");
        assert_eq!(move_file("main.yaml", "sub/main.yaml").unwrap(), json!({"source": "main.yaml", "target": "sub/main.yaml"}));
        assert_eq!(items()["Main"]["file"], "sub/main.yaml");
        assert_eq!(delete_file("Main").unwrap(), json!({"path": "sub/main.yaml"}));
        assert_eq!(items(), json!({}));
        assert_eq!(delete_file("Main").unwrap_err().to_string(), "rotating scene file not found");
        reset();
    }

    #[tokio::test]
    async fn uploads_must_be_new_valid_files() {
        let _guard = SERIAL.lock().await;
        reset();
        let added = add_uploads(vec![("My Rotation!.YAML".into(), VALID.as_bytes().to_vec())], "").unwrap();
        assert_eq!(added, json!([{"name": "My_Rotation_.YAML", "path": "My_Rotation_.YAML"}]));
        assert_eq!(add_uploads(vec![("My Rotation!.YAML".into(), VALID.as_bytes().to_vec())], "").unwrap_err().to_string(), "rotating scene file already exists: My_Rotation_.YAML");
        assert_eq!(add_uploads(vec![("a.txt".into(), b"x".to_vec())], "").unwrap_err().to_string(), "unsupported rotating scene file type: a.txt");
        assert_eq!(add_uploads(vec![("noext".into(), VALID.as_bytes().to_vec())], "").unwrap_err().to_string(), "unsupported rotating scene file type: noext");
        assert!(add_uploads(vec![("empty.yaml".into(), Vec::new())], "").is_err());
        assert!(add_uploads(vec![("../x.yaml".into(), VALID.as_bytes().to_vec())], "../out").is_err());
        reset();
    }

    #[tokio::test]
    async fn a_rotation_starts_advances_and_stops() {
        let _guard = SERIAL.lock().await;
        reset();
        edit_file("main", VALID).unwrap();
        assert!(!start("missing").await);
        assert_eq!(runtime_state(), json!({"active": false}));
        // OBS is not connected, so the switch is a no-op that still succeeds, as in TS.
        assert!(start("Main").await);
        assert_eq!(runtime_state(), json!({"name": "Main", "sceneUuid": "aaa", "index": 0, "active": true}));
        assert_eq!(template_scenes()["Main"]["current_index"], 0);
        // the rotation's own scene keeps it running, another one ends it
        program_scene_changed("aaa");
        assert_eq!(runtime_state()["active"], true);
        let generation = state().generation;
        let callback = advance(generation, Arc::new(items_config("Main")));
        callback().await;
        assert_eq!(runtime_state(), json!({"name": "Main", "sceneUuid": "bbb", "index": 1, "active": true}));
        callback().await;
        assert_eq!(runtime_state()["index"], 0, "wraps around");
        program_scene_changed("other");
        assert_eq!(runtime_state(), json!({"active": false}));
        // a callback of a stopped rotation does nothing
        callback().await;
        assert_eq!(runtime_state(), json!({"active": false}));
        assert_eq!(template_scenes()["Main"]["active"], false);
        reset();
    }

    fn items_config(name: &str) -> Config { state().scenes.iter().find(|config| config.name == name).cloned().unwrap() }
}
