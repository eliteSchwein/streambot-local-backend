//! Auto macros (TS AutoMacroHelper, AutoMacroTask, `api/AutoMacro/*`, `macro/toggle_auto`): macros
//! that run by themselves every interval (at least 50 ms). The definitions are files in
//! `auto_macros/`; the countdown state is only kept in memory and published to the panel.
use super::js;
use crate::{abstracts::{api::{api_error, Api, ApiFuture, FnApi, UploadedFile}, macro_task::{MacroTask, TaskFuture, Variables}}, config::managed::{sanitize_file_name, write_atomic, Folder, Spec}, internal::{log, runtime}, server::{apis::register, registry}};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Map, Value};
use std::{path::Path, sync::{LazyLock, Mutex, MutexGuard}, time::{Duration, SystemTime, UNIX_EPOCH}};

const SPEC: Spec = Spec { folder: "auto_macros", label: "auto macro", extensions: &["yaml", "yml", "json"] };
pub const MIN_INTERVAL_MS: f64 = 50.0;
const DEFAULT_INTERVAL_MS: f64 = 10.0 * 60.0 * 1000.0;
const NOTIFY_INTERVAL_MS: f64 = 250.0;

fn folder() -> Folder { Folder::new(SPEC) }

/// TS `AutoMacroRuntime`. Times are milliseconds (JS numbers).
#[derive(Clone)]
struct AutoMacro {
    name: String,
    enabled: bool,
    default_enabled: bool,
    /// Seconds, kept for the existing panels and configs.
    interval: f64,
    current_interval: f64,
    interval_ms: f64,
    current_interval_ms: f64,
    /// Runtime-only override, never written to the file.
    temporary_interval_ms: Option<f64>,
    temporary_interval_until: Option<f64>,
    next_run_at: f64,
    macros: Vec<String>,
    file: String,
}

impl AutoMacro {
    fn effective_interval_ms(&self) -> f64 { self.temporary_interval_ms.unwrap_or(self.interval_ms) }

    /// The JSON the panel gets: TS property order, unset values left out.
    fn to_json(&self) -> Value {
        let mut value = json!({
            "name": self.name, "enabled": self.enabled, "default_enabled": self.default_enabled,
            "interval": js::number(self.interval), "current_interval": js::number(self.current_interval),
            "interval_ms": js::number(self.interval_ms), "current_interval_ms": js::number(self.current_interval_ms),
            "next_run_at": js::number(self.next_run_at), "macros": self.macros, "file": self.file,
        });
        if let Some(ms) = self.temporary_interval_ms { value["temporary_interval_ms"] = js::number(ms); }
        if let Some(until) = self.temporary_interval_until { value["temporary_interval_until"] = js::number(until); }
        value
    }
}

#[derive(Default)]
struct State { macros: Vec<AutoMacro>, last_notify_at: f64 }

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Default::default);

fn state() -> MutexGuard<'static, State> { STATE.lock().unwrap_or_else(|e| e.into_inner()) }

fn now() -> f64 { SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |elapsed| elapsed.as_millis() as f64) }

fn declared_name(path: &Path) -> Option<String> {
    Folder::parse(path, &std::fs::read_to_string(path).ok()?).ok()?.get("name")?.as_str().map(str::to_owned)
}

// ---- configs --------------------------------------------------------------------------------

/// TS `normalizeMacroList`: an array, or a comma separated string.
fn macro_list(value: &Value) -> Vec<String> {
    match value {
        Value::Array(list) => list.iter().map(js::to_string).filter(|name| !name.is_empty()).collect(),
        Value::String(text) => text.split(',').map(str::trim).filter(|name| !name.is_empty()).map(str::to_owned).collect(),
        _ => Vec::new(),
    }
}

fn is_set(value: &Value) -> bool { !(value.is_null() || value.as_str() == Some("")) }

/// TS `normalizeIntervalMilliseconds`: `interval_ms`, else `interval` (seconds), else `interval_minutes`.
fn interval_ms(config: &Value) -> f64 {
    let parse = |value: &Value, factor: f64| {
        let parsed = js::to_number(value);
        if !parsed.is_finite() || parsed <= 0.0 { DEFAULT_INTERVAL_MS } else { MIN_INTERVAL_MS.max((parsed * factor).round()) }
    };
    if is_set(&config["interval_ms"]) { return parse(&config["interval_ms"], 1.0); }
    if is_set(&config["interval"]) { return parse(&config["interval"], 1000.0); }
    if is_set(&config["interval_minutes"]) { return parse(&config["interval_minutes"], 60_000.0); }
    DEFAULT_INTERVAL_MS
}

/// TS `normalizeAutoMacroConfig`.
fn normalize(config: &Value, fallback_name: &str, file: &str) -> Option<AutoMacro> {
    let macros = macro_list(&config["macros"]);
    if macros.is_empty() { log::warn(&format!("the auto macros {fallback_name} has no macros defined!")); return None; }
    let interval_ms = interval_ms(config);
    let configured = if !config["current_interval_ms"].is_null() { js::to_number(&config["current_interval_ms"]) }
        else if !config["current_interval"].is_null() { js::to_number(&config["current_interval"]) * 1000.0 }
        else { interval_ms };
    let current_ms = if configured.is_finite() && configured > 0.0 { interval_ms.min(0f64.max(configured.round())) } else { interval_ms };
    let flag = |key: &str| config.get(key).filter(|v| !v.is_null()).map(js::truthy);
    Some(AutoMacro {
        name: config.get("name").filter(|v| !v.is_null()).map_or_else(|| fallback_name.to_owned(), js::to_string),
        enabled: flag("enabled").or_else(|| flag("default_enabled")).unwrap_or(false),
        default_enabled: flag("default_enabled").unwrap_or(false),
        interval: interval_ms / 1000.0, current_interval: current_ms / 1000.0, interval_ms, current_interval_ms: current_ms,
        temporary_interval_ms: None, temporary_interval_until: None,
        next_run_at: now() + current_ms, macros, file: file.to_owned(),
    })
}

fn notify_update() { let list: Vec<Value> = state().macros.iter().map(AutoMacro::to_json).collect(); registry::notify("notify_auto_macros_update", Value::Array(list)); }

/// TS `initAutoMacros`: reads every file of the folder.
pub fn init() {
    log::regular("init auto macros");
    let folder = folder();
    let mut macros = Vec::new();
    let _ = std::fs::create_dir_all(folder.root());
    for path in folder.walk(folder.root()) {
        let loaded = std::fs::read_to_string(&path).map_err(anyhow::Error::from).and_then(|content| Folder::parse(&path, &content));
        match loaded {
            Ok(config) => {
                let fallback = config.get("name").filter(|v| !v.is_null()).map_or_else(|| path.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default(), js::to_string);
                if let Some(auto_macro) = normalize(&config, &fallback, &folder.relative(&path)) {
                    log::regular(&format!("loaded auto macros {}", auto_macro.name));
                    macros.push(auto_macro);
                }
            }
            Err(error) => log::warn(&format!("failed to load auto macro file {}: {error:#}", path.display())),
        }
    }
    log::success(&format!("loaded {} auto macros", macros.len()));
    state().macros = macros;
    notify_update();
}

// ---- running --------------------------------------------------------------------------------

/// TS `updateAutoMacros`: counts the enabled ones down and starts those that are due.
async fn update() {
    let now = now();
    let mut due: Vec<Vec<String>> = Vec::new();
    let notify = {
        let mut state = state();
        for auto_macro in state.macros.iter_mut() {
            if auto_macro.temporary_interval_until.is_some_and(|until| until <= now) {
                auto_macro.temporary_interval_ms = None;
                auto_macro.temporary_interval_until = None;
                auto_macro.next_run_at = now + auto_macro.interval_ms;
                auto_macro.current_interval_ms = auto_macro.interval_ms;
                auto_macro.current_interval = auto_macro.interval;
                log::regular(&format!("temporary interval expired for auto macro {}; restored {}ms", auto_macro.name, js::to_string(&js::number(auto_macro.interval_ms))));
            }
            if !auto_macro.enabled { continue; }
            let effective = auto_macro.effective_interval_ms();
            let remaining = 0f64.max(auto_macro.next_run_at - now);
            auto_macro.current_interval_ms = remaining;
            auto_macro.current_interval = remaining / 1000.0;
            if remaining > 0.0 { continue; }
            // Scheduled from now: no burst catch-up after a stall.
            auto_macro.next_run_at = now + effective;
            auto_macro.current_interval_ms = effective;
            auto_macro.current_interval = effective / 1000.0;
            log::regular(&format!("trigger auto macro {}", auto_macro.name));
            due.push(auto_macro.macros.clone());
        }
        let notify = now - state.last_notify_at >= NOTIFY_INTERVAL_MS;
        if notify { state.last_notify_at = now; }
        notify
    };
    // Each run on its own, so a long macro does not hold up the 50 ms tick.
    for list in due {
        runtime::spawn(async move { for name in list { super::trigger(&name, Map::new()).await; } });
    }
    if notify { notify_update(); }
}

/// The 50 ms scheduler (TS `initialSchedulers`).
pub fn start() {
    runtime::spawn(async {
        let mut ticker = tokio::time::interval(Duration::from_millis(50));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop { ticker.tick().await; update().await; }
    });
}

/// TS `toggleAutoMacro`.
pub fn toggle(name: &str, enabled: bool) {
    for auto_macro in state().macros.iter_mut().filter(|auto_macro| auto_macro.name == name) {
        auto_macro.enabled = enabled;
        let effective = auto_macro.effective_interval_ms();
        if enabled {
            let remaining = 0f64.max(if auto_macro.current_interval_ms != 0.0 { auto_macro.current_interval_ms } else { effective });
            auto_macro.next_run_at = now() + remaining;
        } else {
            auto_macro.current_interval_ms = effective;
            auto_macro.current_interval = effective / 1000.0;
            auto_macro.next_run_at = now() + effective;
        }
    }
    notify_update();
}

/// TS `setTemporaryAutoMacroInterval`: another interval, for a while or until reset.
fn set_temporary_interval(name: &Value, interval_ms: f64, duration_ms: Option<f64>) -> Result<Value> {
    let name = if name.is_null() { String::new() } else { js::to_string(name).trim().to_owned() };
    if name.is_empty() { bail!("auto macro name is required"); }
    if !interval_ms.is_finite() || interval_ms <= 0.0 { bail!("auto macro interval must be greater than 0"); }
    if duration_ms.is_some_and(|duration| !duration.is_finite() || duration <= 0.0) { bail!("temporary auto macro duration must be greater than 0"); }
    let normalized = MIN_INTERVAL_MS.max(interval_ms.round());
    let now = now();
    let result = {
        let mut state = state();
        let auto_macro = state.macros.iter_mut().find(|entry| entry.name == name).ok_or_else(|| anyhow!("auto macro not found: {name}"))?;
        auto_macro.temporary_interval_ms = Some(normalized);
        auto_macro.temporary_interval_until = duration_ms.map(|duration| now + duration.round());
        auto_macro.current_interval_ms = normalized;
        auto_macro.current_interval = normalized / 1000.0;
        auto_macro.next_run_at = now + normalized;
        log::regular(&format!("temporary interval for auto macro {}: {}ms{}", auto_macro.name, js::to_string(&js::number(normalized)),
            duration_ms.map_or(" until reset".to_owned(), |duration| format!(" for {}ms", js::to_string(&js::number(duration.round()))))));
        auto_macro.to_json()
    };
    notify_update();
    Ok(result)
}

/// TS `resetTemporaryAutoMacroInterval`.
fn reset_temporary_interval(name: &Value) -> Result<Value> {
    let name = if name.is_null() { String::new() } else { js::to_string(name).trim().to_owned() };
    if name.is_empty() { bail!("auto macro name is required"); }
    let result = {
        let mut state = state();
        let auto_macro = state.macros.iter_mut().find(|entry| entry.name == name).ok_or_else(|| anyhow!("auto macro not found: {name}"))?;
        auto_macro.temporary_interval_ms = None;
        auto_macro.temporary_interval_until = None;
        auto_macro.current_interval_ms = auto_macro.interval_ms;
        auto_macro.current_interval = auto_macro.interval;
        auto_macro.next_run_at = now() + auto_macro.interval_ms;
        log::regular(&format!("reset temporary interval for auto macro {} to {}ms", auto_macro.name, js::to_string(&js::number(auto_macro.interval_ms))));
        auto_macro.to_json()
    };
    notify_update();
    Ok(result)
}

/// TS `isAutoMacroPresent`: loaded, or a file that declares the name.
async fn is_present(name: &str) -> bool {
    let name = name.trim().to_owned();
    if name.is_empty() { return false; }
    if state().macros.iter().any(|auto_macro| auto_macro.name == name) { return true; }
    tokio::task::spawn_blocking(move || {
        let folder = folder();
        folder.walk(folder.root()).iter().any(|path| declared_name(path).as_deref() == Some(name.as_str()) || path.file_stem().is_some_and(|stem| stem.to_string_lossy() == name))
    }).await.unwrap_or(false)
}

// ---- macro task -----------------------------------------------------------------------------

/// A number the way the task reads it: strings are trimmed, an empty one is NaN.
fn task_number(value: &Value) -> f64 {
    match value { Value::String(text) if text.trim().is_empty() => f64::NAN, other => js::to_number(other) }
}

fn unit_factor(unit: &Value, fallback: f64) -> f64 {
    match js::to_string(&if unit.is_null() { json!("") } else { unit.clone() }).trim().to_lowercase().as_str() {
        "ms" | "milliseconds" => 1.0, "s" | "seconds" => 1000.0, "min" | "minutes" => 60_000.0, "h" | "hours" => 3_600_000.0, _ => fallback,
    }
}

struct AutoMacroTask;
impl MacroTask for AutoMacroTask {
    fn channel(&self) -> &'static str { "auto_macro" }
    fn handle<'a>(&'a self, method: &'a str, data: Value, _variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            let name = ["name", "autoMacro"].iter().find_map(|key| data.get(*key).filter(|v| !v.is_null())).cloned().unwrap_or(Value::Null);
            let text = if name.is_null() { String::new() } else { js::to_string(&name) };
            match method {
                "enable" | "start" => toggle(&text, true),
                "disable" | "stop" => toggle(&text, false),
                "set_interval" | "temporary_interval" => {
                    // The values may come from templates (`${interval}000`), so they can be strings.
                    let interval_ms = if is_set(&data["interval_ms"]) { task_number(&data["interval_ms"]) } else { task_number(&data["interval"]) * unit_factor(&data["interval_unit"], 1000.0) };
                    let duration_ms = if is_set(&data["duration_ms"]) { Some(task_number(&data["duration_ms"])) }
                        else if is_set(&data["duration"]) { Some(task_number(&data["duration"]) * unit_factor(&data["duration_unit"], 1000.0)) } else { None };
                    if !interval_ms.is_finite() || interval_ms <= 0.0 { bail!("auto_macro set_interval requires interval_ms or interval"); }
                    set_temporary_interval(&name, MIN_INTERVAL_MS.max(interval_ms), duration_ms)?;
                }
                "reset_interval" | "reset_temporary_interval" => { reset_temporary_interval(&name)?; }
                _ => {}
            }
            Ok(())
        })
    }
}

pub fn register_task() {
    super::register_task(AutoMacroTask);
    // `function: toggle_auto_macro`: `name` must be the exact text, `enabled` any value but undefined.
    super::tasks::register_function("toggle_auto_macro", |data, _| Box::pin(async move {
        if let (Some(name), Some(enabled)) = (data.get("name").filter(|name| js::truthy(name)), data.get("enabled")) {
            if let Some(name) = name.as_str() { toggle(name, js::truthy(enabled)); }
        }
        Ok(())
    }));
}

// ---- files and APIs -------------------------------------------------------------------------

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work).await.map_err(|error| anyhow!("file task failed: {error}"))?
}

fn field(data: &Value, key: &str) -> String { data.get(key).filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default() }

/// `data.path ?? data.file ?? data.name`.
fn path_of(data: &Value) -> String { ["path", "file", "name"].iter().find_map(|key| data.get(*key).filter(|v| !v.is_null())).map(js::to_string).unwrap_or_default() }

fn okay(result: Result<Value>) -> Value {
    match result {
        Ok(Value::Object(fields)) => { let mut response = Map::new(); response.insert("status".into(), json!("okay")); response.extend(fields); Value::Object(response) }
        Ok(other) => json!({"status": "okay", "result": other}),
        Err(error) => api_error(error),
    }
}

/// TS `addAutoMacroFilesFromUpload`: `(file name, bytes)` pairs, validated and saved below `target_path`.
/// A bad file stops the upload; the files before it stay.
fn upload_into(folder: &Folder, files: Vec<(String, Vec<u8>)>, target_path: &str) -> Result<Vec<Value>> {
    let target = folder.resolve(target_path)?;
    std::fs::create_dir_all(&target)?;
    let mut added = Vec::new();
    for (original, data) in files {
        let path = Path::new(&original);
        let extension = path.extension().map_or_else(|| "yaml".to_owned(), |extension| extension.to_string_lossy().to_lowercase());
        let stem = path.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
        if !SPEC.extensions.contains(&extension.as_str()) { bail!("unsupported auto macro file type: {original}"); }
        let name = format!("{}.{extension}", sanitize_file_name(&stem, "auto_macro"));
        let file = target.join(&name);
        let content = String::from_utf8_lossy(&data).into_owned();
        Folder::parse(&file, &content)?;
        write_atomic(&file, &content)?;
        added.push(json!({"name": name, "path": folder.relative(&file), "type": "file", "extension": extension}));
    }
    Ok(added)
}

/// `auto_macro/upload`: a multipart POST. TS answers `{data: {error: true, message}, status: 400}` on errors.
struct UploadApi;

impl Api for UploadApi {
    fn rest_endpoint(&self) -> Option<&str> { Some("auto_macro/upload") }
    fn rest_post(&self) -> bool { true }
    fn handle(&self, _data: Value) -> ApiFuture<'_> { Box::pin(async { json!({"error": true, "message": "expected multipart/form-data"}) }) }
    fn handle_upload(&self, data: Value, files: Vec<UploadedFile>) -> ApiFuture<'_> {
        Box::pin(async move {
            let target = ["path", "target_path", "targetPath"].iter().find_map(|key| data.get(*key).filter(|value| !value.is_null())).map(js::to_string).unwrap_or_default();
            let files = files.into_iter().map(|file| (file.file_name.unwrap_or_else(|| "auto_macro.yaml".into()), file.data)).collect();
            match blocking(move || upload_into(&folder(), files, &target)).await {
                Ok(added) => { init(); crate::system::storage::emit_update(); json!({"status": "okay", "added": added}) }
                Err(error) => { let message = error.to_string(); json!({"error": true, "message": if message.is_empty() { "upload failed".to_owned() } else { message }}) }
            }
        })
    }
}

pub fn register_apis() -> Result<(), String> {
    register(UploadApi)?;
    register(FnApi::post("macro/toggle_auto", "toggle_auto_macro", |data| async move {
        let (name, enabled) = (data.get("name").filter(|v| js::truthy(v)), data.get("enable").filter(|v| !v.is_null()));
        let (Some(name), Some(enabled)) = (name, enabled) else { return api_error("missing parameters") };
        toggle(&js::to_string(name), js::truthy(enabled));
        Value::Null
    }))?;
    register(FnApi::post("auto_macro/list", "auto_macro_list", |data| async move {
        let path = field(&data, "path");
        let input = path.clone();
        match blocking(move || folder().list(&input)).await { Ok(files) => json!({"path": path, "files": files}), Err(error) => api_error(error) }
    }))?;
    register(FnApi::post("auto_macro/read", "auto_macro_read", |data| async move {
        let input = path_of(&data);
        okay(blocking(move || folder().read(&input, declared_name)).await)
    }))?;
    register(FnApi::post("auto_macro/edit", "auto_macro_edit", |data| async move {
        let (input, content) = (path_of(&data), field(&data, "content"));
        let saved = blocking(move || { let folder = folder(); let path = folder.edit(&input, &content, declared_name)?; Ok(json!({"path": folder.relative(&path)})) }).await;
        if saved.is_ok() { init(); crate::system::storage::emit_update(); }
        okay(saved)
    }))?;
    register(FnApi::post("auto_macro/delete", "auto_macro_delete", |data| async move {
        let input = path_of(&data);
        let deleted = blocking(move || {
            let folder = folder();
            let path = folder.resolve_existing(&input, declared_name)?;
            if path.is_dir() { std::fs::remove_dir_all(&path)?; } else { std::fs::remove_file(&path)?; }
            Ok(json!({"path": folder.relative(&path)}))
        }).await;
        if deleted.is_ok() { init(); crate::system::storage::emit_update(); }
        okay(deleted)
    }))?;
    register(FnApi::post("auto_macro/move", "auto_macro_move", |data| async move {
        let (source, target) = (field(&data, "source"), field(&data, "target"));
        let moved = blocking(move || { let folder = folder(); folder.rename(&source, &target)?; Ok(json!({"source": folder.normalize(&source)?, "target": folder.normalize(&target)?})) }).await;
        if moved.is_ok() { init(); crate::system::storage::emit_update(); }
        okay(moved)
    }))?;
    register(FnApi::post("auto_macro/exists", "auto_macro_exists", |data| async move {
        let name = field(&data, "name").trim().to_owned();
        if name.is_empty() { return api_error("auto macro name is required"); }
        let exists = is_present(&name).await;
        json!({"name": name, "exists": exists})
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tests share the auto macro list.
    static STATE_LOCK: Mutex<()> = Mutex::new(());

    #[tokio::test]
    async fn the_function_toggles_an_auto_macro_by_its_exact_name() {
        let _state = STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        register_task();
        let entry = normalize(&json!({"name": "toggle_fn_test", "macros": ["x"]}), "toggle_fn_test", "t.yaml").unwrap();
        state().macros.push(entry);
        let enabled = || state().macros.iter().find(|entry| entry.name == "toggle_fn_test").map(|entry| entry.enabled);
        let run = |data: Value| async move { crate::macros::tasks::FunctionMacroTask.handle("toggle_auto_macro", data, &Variables::default()).await.unwrap() };
        run(json!({"name": "toggle_fn_test", "enabled": false})).await;
        assert_eq!(enabled(), Some(false));
        run(json!({"name": "toggle_fn_test"})).await;
        run(json!({"name": 5, "enabled": true})).await;
        assert_eq!(enabled(), Some(false), "no `enabled`, or a name that is not text, changes nothing");
        run(json!({"name": "toggle_fn_test", "enabled": true})).await;
        assert_eq!(enabled(), Some(true));
        state().macros.retain(|entry| entry.name != "toggle_fn_test");
    }

    #[test]
    fn uploads_are_validated_and_named_like_the_editor_does() {
        let root = std::env::temp_dir().join(format!("streambot-auto-upload-{}", uuid::Uuid::new_v4()));
        let folder = Folder::at(root.clone(), SPEC);
        let added = upload_into(&folder, vec![("My Macro!.YML".into(), b"name: x\n".to_vec()), ("plain".into(), b"".to_vec()), (".yaml".into(), b"{}".to_vec())], "/sub").unwrap();
        assert_eq!(added.iter().map(|entry| entry["path"].as_str().unwrap()).collect::<Vec<_>>(), ["sub/My_Macro_.yml", "sub/plain.yaml", "sub/yaml.yaml"]);
        assert_eq!(added[0]["extension"], "yml");
        assert_eq!(upload_into(&folder, vec![("a.txt".into(), vec![])], "").unwrap_err().to_string(), "unsupported auto macro file type: a.txt");
        assert!(upload_into(&folder, vec![("bad.json".into(), b"{".to_vec())], "").is_err());
        assert!(!root.join("bad.json").exists());
        assert!(upload_into(&folder, vec![], "../out").is_err());
    }

    #[test]
    fn intervals_prefer_ms_then_seconds_then_minutes() {
        assert_eq!(interval_ms(&json!({"interval_ms": 10})), 50.0);
        assert_eq!(interval_ms(&json!({"interval_ms": "1500", "interval": 3})), 1500.0);
        assert_eq!(interval_ms(&json!({"interval": 2.5})), 2500.0);
        assert_eq!(interval_ms(&json!({"interval_minutes": 2})), 120_000.0);
        assert_eq!(interval_ms(&json!({"interval": -1})), DEFAULT_INTERVAL_MS);
        assert_eq!(interval_ms(&json!({})), DEFAULT_INTERVAL_MS);
    }

    #[test]
    fn configs_are_normalized_like_ts() {
        assert!(normalize(&json!({"interval": 5}), "empty", "empty.yaml").is_none());
        let config = json!({"macros": "a, b,,c", "interval": 4, "default_enabled": true, "current_interval": 1});
        let auto_macro = normalize(&config, "fallback", "sub/x.yaml").unwrap();
        assert_eq!((auto_macro.name.as_str(), auto_macro.enabled, auto_macro.macros.clone()), ("fallback", true, vec!["a".to_owned(), "b".into(), "c".into()]));
        assert_eq!((auto_macro.interval_ms, auto_macro.current_interval_ms), (4000.0, 1000.0));
        let json = auto_macro.to_json();
        assert_eq!(json.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["name", "enabled", "default_enabled", "interval", "current_interval", "interval_ms", "current_interval_ms", "next_run_at", "macros", "file"]);
        assert_eq!((json["interval"].clone(), json["current_interval"].clone()), (json!(4), json!(1)));
    }

    #[test]
    fn units_and_numbers_of_the_task() {
        assert_eq!(unit_factor(&json!("Minutes"), 1000.0), 60_000.0);
        assert_eq!(unit_factor(&Value::Null, 1000.0), 1000.0);
        assert!(task_number(&json!("  ")).is_nan());
        assert_eq!(task_number(&json!(" 5 ")), 5.0);
    }

    #[test]
    fn temporary_intervals_are_set_and_reset() {
        let _state = STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        state().macros = vec![normalize(&json!({"macros": ["m"], "interval": 60, "name": "auto-test-1"}), "x", "x.yaml").unwrap()];
        let result = set_temporary_interval(&json!("auto-test-1"), 10.0, Some(1000.0)).unwrap();
        assert_eq!(result["temporary_interval_ms"], 50, "the minimum is 50 ms");
        let result = set_temporary_interval(&json!("auto-test-1"), 100.0, Some(1000.0)).unwrap();
        assert_eq!((result["temporary_interval_ms"].clone(), result["current_interval_ms"].clone()), (json!(100), json!(100)));
        assert!(set_temporary_interval(&json!("nope"), 100.0, None).unwrap_err().to_string().contains("not found"));
        assert!(set_temporary_interval(&json!("auto-test-1"), -1.0, None).is_err());
        let reset = reset_temporary_interval(&json!("auto-test-1")).unwrap();
        assert!(reset.get("temporary_interval_ms").is_none() && reset["current_interval_ms"] == 60_000);
        state().macros.clear();
    }
}
