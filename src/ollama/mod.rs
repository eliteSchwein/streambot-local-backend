//! Ollama and the other AI providers (TS OllamaHelper): the integration settings, the panel's
//! `notify_ollama_update`, and the `ollama/*` APIs. The managed Ollama process, model downloads and the
//! chat requests are in the sibling modules.
pub mod client;
pub mod config;
pub mod models;
pub mod chat;
pub mod macro_task;
pub mod service;
pub mod tools;
pub mod vulkan;

use crate::{abstracts::api::FnApi, internal::{log, runtime}, macros::js, server::{apis::register, registry}, update::{self, progress::{run_install_script, scale_percent, Progress}}};
use client::{Api, NON_CHAT_TIMEOUT};
use serde_json::{json, Map, Value};
use service::{Layout, SERVICE_NAME};
use std::{sync::{atomic::{AtomicBool, Ordering::SeqCst}, Arc, LazyLock, Mutex, MutexGuard}, time::{Duration, Instant}};

/// What the panels show; nothing of it is stored.
#[derive(Default)]
struct State {
    running: bool,
    installing: bool,
    changing_model: bool,
    external_models: Vec<String>,
    error: String,
    /// Install of the runtime or a model change: `{stage, percent, completed, total, unit, model, message}`.
    progress: Option<Value>,
    /// Install of the Vulkan extension.
    vulkan_install: Option<Value>,
    vulkan: Option<Value>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));

/// Short, synchronous access only; never held across an await.
fn state() -> MutexGuard<'static, State> { STATE.lock().unwrap_or_else(|e| e.into_inner()) }

#[cfg(test)]
fn root() -> std::path::PathBuf { Layout::real().root() }
pub fn is_installed() -> bool { Layout::real().is_installed() }

fn provider_of(section: &Value) -> &'static str { if section.get("external_provider").and_then(Value::as_str) == Some("openai") { "openai" } else { "ollama" } }
fn is_external(section: &Value) -> bool { section.get("external").is_some_and(js::truthy) }
fn is_enabled(section: &Value) -> bool { section.get("enabled").is_some_and(js::truthy) }
pub(crate) fn is_external_ollama(section: &Value) -> bool { is_external(section) && provider_of(section) == "ollama" }
fn is_external_openai(section: &Value) -> bool { is_external(section) && provider_of(section) == "openai" }

fn provider_config(section: &Value, key: &str) -> Value {
    let config = section.get(key).cloned().unwrap_or(Value::Null);
    json!({"url": config::text(&config, "url").to_owned(), "model": config.get("model").filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default(), "has_api_key": config.get("api_key").is_some_and(js::truthy)})
}

/// The context size sent to Ollama: the user's value, else the recommendation for the model (managed Ollama only,
/// `recommended` is 0 for external servers), else 0 (Ollama's default).
pub fn effective_context_size(section: &Value, recommended: u64) -> u64 {
    if is_external_openai(section) { return 0; }
    let own = models::normalize_context_size(section.get("context_size").unwrap_or(&Value::Null));
    if own > 0 { own } else { recommended }
}

/// TS `getOllamaUpdate`.
pub async fn update() -> Value {
    let section = config::get().await;
    let model = config::text(&section, "model");
    let external = is_external(&section);
    let provider = provider_of(&section);
    let tiers = models::read_tiers();
    let ram = models::ram_mib();
    let recommended: Vec<(String, models::Recommendation)> = tiers.as_ref().map(|tiers| models::recommendations(tiers, ram)).unwrap_or_default();
    let mut state = state();
    if let Err(message) = &tiers { state.error = message.clone(); }
    let active = provider_config(&section, if provider == "openai" { "external_openai" } else { "external_ollama" });
    let recommendations: Map<String, Value> = recommended.iter().map(|(name, recommendation)| (name.clone(), json!(recommendation))).collect();
    json!({
        "enabled": is_enabled(&section),
        "installed": external || is_installed(),
        "running": state.running,
        "installing": state.installing,
        "changing_model": state.changing_model,
        "progress": state.progress,
        "vulkan_install": state.vulkan_install,
        "vulkan": state.vulkan,
        "model": model,
        "models": if external { json!(state.external_models) } else { json!(recommended.iter().map(|(name, _)| name).collect::<Vec<_>>()) },
        "recommended_model": if external { String::new() } else { tiers.as_ref().map(|tiers| models::recommended_model(tiers, ram)).unwrap_or_default() },
        "model_recommendations": if external { json!({}) } else { Value::Object(recommendations) },
        "context_size": models::normalize_context_size(section.get("context_size").unwrap_or(&Value::Null)),
        "recommended_context_size": if external { 0 } else { models::context_size_of(&recommended, &model) },
        "effective_context_size": effective_context_size(&section, if external { 0 } else { models::context_size_of(&recommended, &model) }),
        "min_context_size": models::MIN_CONTEXT_SIZE,
        "max_context_size": models::MAX_CONTEXT_SIZE,
        "ram_mib": ram,
        "external": external,
        "external_provider": provider,
        "external_url": active["url"],
        "has_api_key": active["has_api_key"],
        "external_ollama": provider_config(&section, "external_ollama"),
        "external_openai": provider_config(&section, "external_openai"),
        "error": state.error,
    })
}

/// `notify_ollama_update` (TS `emitOllamaUpdate`).
pub fn emit_update() {
    /// One at a time: an update that was built earlier must not be sent after a newer one.
    static EMITTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    runtime::spawn(async {
        let _emitting = EMITTING.lock().await;
        registry::notify("notify_ollama_update", update().await);
    });
}

// --- progress ---------------------------------------------------------------------------------------------

const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(250);
static EMIT_PENDING: AtomicBool = AtomicBool::new(false);

/// Progress changes very often (curl, the pull stream): at most one update per interval.
fn emit_throttled() {
    if EMIT_PENDING.swap(true, SeqCst) { return; }
    runtime::spawn(async { tokio::time::sleep(PROGRESS_EMIT_INTERVAL).await; EMIT_PENDING.store(false, SeqCst); emit_update(); });
}

/// `{stage, percent?, completed?, total?, unit?, model?, message?}`; unset fields are left out like `undefined` in TS.
fn progress(stage: &str, fields: &[(&str, Value)]) -> Value {
    let mut map = Map::new();
    map.insert("stage".into(), json!(stage));
    for (key, value) in fields { if !value.is_null() { map.insert((*key).into(), value.clone()); } }
    Value::Object(map)
}

fn set_progress(value: Option<Value>) {
    let some = value.is_some();
    state().progress = value;
    if some { emit_throttled(); } else { emit_update(); }
}

fn set_vulkan_progress(value: Option<Value>) {
    let some = value.is_some();
    state().vulkan_install = value;
    if some { emit_throttled(); } else { emit_update(); }
}

fn set_error(message: &str) { state().error = message.to_owned(); }

// --- install and process ------------------------------------------------------------------------------------

static INSTALLING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// Start/stop run one at a time; a start that finds another start running waits for it.
static TRANSITION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn log_child_output(prefix: &str, line: &str, warn: bool) {
    let line = line.trim();
    if line.is_empty() { return; }
    if warn { log::notice(&format!("{prefix}: {line}")); } else { log::regular(&format!("{prefix}: {line}")); }
}

pub async fn install(force: bool) -> Result<(), String> {
    if !force && is_installed() { return Ok(()); }
    let Ok(_running) = INSTALLING.try_lock() else { let _ = INSTALLING.lock().await; return Ok(()) };
    { let mut state = state(); state.installing = true; state.error.clear(); }
    emit_update();
    let result = async {
        let script = update::install_script("install_ollama.sh")?;
        log::regular(&format!("install ollama from {}", script.display()));
        run_install_script(&script.to_string_lossy(), 100.0, Arc::new(|step: Progress| set_progress(Some(progress(step.stage, &[("percent", json!(step.percent)), ("message", json!(step.message))]))))).await?;
        if !is_installed() { return Err("ollama installer finished but bin/ollama is missing".to_owned()); }
        log::success("ollama installation is ready");
        Ok(())
    }.await;
    if let Err(message) = &result { set_error(message); }
    state().installing = false;
    set_progress(None);
    result
}

async fn wait_for_ollama(timeout: Duration) -> Result<(), String> {
    let started = Instant::now();
    while started.elapsed() < timeout {
        let ready = match Api::ollama(&config::get().await) { Ok(api) => api.get("/api/tags", Some(Duration::from_millis(1500))).await.is_ok(), Err(_) => false };
        if ready { return Ok(()); }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Err("ollama server did not become ready".into())
}

async fn start_internal() {
    let section = config::get().await;
    if !is_enabled(&section) { return; }
    if is_external(&section) {
        remove_internal().await;
        if is_external_openai(&section) { refresh_external_openai().await; return; }
        refresh_external_ollama().await;
        preload_model().await;
        return;
    }
    if let Err(message) = install(false).await { log::warn(&format!("ollama installation failed: {message}")); return; }
    vulkan::ensure_backend();
    state().error.clear();
    let started = async {
        service::install_service(&Layout::real()).await?;
        wait_for_ollama(Duration::from_secs(30)).await
    }.await;
    match started {
        Ok(()) => {
            state().running = true;
            log::success(&format!("ollama service {SERVICE_NAME} is running"));
            emit_update();
            preload_model().await;
        }
        Err(message) => {
            { let mut state = state(); state.running = false; state.error = message.clone(); }
            log::warn(&format!("ollama startup failed: {message} (see \"journalctl --user -u {SERVICE_NAME}\")"));
            emit_update();
        }
    }
}

pub async fn start() {
    let Ok(_transition) = TRANSITION.try_lock() else { let _ = TRANSITION.lock().await; return };
    start_internal().await;
}

async fn stop_internal() {
    let section = config::get().await;
    if is_external(&section) {
        if is_external_ollama(&section) { unload_external_model().await; }
        state().running = false;
        emit_update();
        return;
    }
    let layout = Layout::real();
    if layout.is_service_installed() {
        if let Err(message) = tools::systemctl_user(&["stop", SERVICE_NAME]).await { log::warn(&format!("failed to stop ollama service: {message}")); }
    }
    state().running = false;
    emit_update();
}

pub async fn stop() {
    let _transition = TRANSITION.lock().await;
    stop_internal().await;
}

/// App shutdown: the managed Ollama is a standalone service and keeps running (usable over SSH); only an external model is unloaded.
pub async fn shutdown() {
    let _transition = TRANSITION.lock().await;
    if is_external_ollama(&config::get().await) { unload_external_model().await; }
}

/// External provider: the managed service and the local models are not needed (the runtime is kept for a later switch back).
async fn remove_internal() {
    let layout = Layout::real();
    if service::uninstall_service(&layout).await { state().running = false; }
    if let Err(message) = service::delete_models(&layout) { set_error(&message); log::warn(&format!("failed to delete local ollama models: {message}")); }
}

/// Disabling removes the whole Ollama directory (TS `purgeOllama`).
pub async fn purge() -> Result<Value, String> {
    stop().await;
    let layout = Layout::real();
    service::uninstall_service(&layout).await;
    // An installer that is still running must finish first, or it recreates the files.
    let _installer = INSTALLING.lock().await;
    let root = layout.root();
    if root.exists() {
        if let Err(error) = std::fs::remove_dir_all(&root) {
            set_error(&error.to_string());
            emit_update();
            return Err(error.to_string());
        }
        log::success(&format!("ollama purged from {}", root.display()));
    }
    { let mut state = state(); state.running = false; state.installing = false; state.changing_model = false; state.error.clear(); }
    emit_update();
    Ok(update().await)
}

pub async fn restart() -> Result<Value, String> {
    let section = config::get().await;
    if !is_enabled(&section) { return Err("ollama integration is disabled".into()); }
    if is_external(&section) {
        remove_internal().await;
        if is_external_openai(&section) { refresh_external_openai().await; return Ok(update().await); }
        refresh_external_ollama().await;
        preload_model().await;
        return Ok(update().await);
    }
    stop().await;
    start().await;
    Ok(update().await)
}

/// Brings the process in line with the settings (TS `syncOllamaIntegration`). The managed install and the model
/// download run to the end here, like in TS (the boot stage `starting_ollama` waits for them).
pub async fn sync(force_install: bool) -> Value {
    let section = config::get().await;
    if !is_enabled(&section) {
        if let Err(message) = purge().await { log::warn(&format!("ollama purge failed: {message}")); }
        state().external_models.clear();
        return update().await;
    }
    if is_external(&section) {
        remove_internal().await;
        if is_external_openai(&section) { refresh_external_openai().await; return update().await; }
        refresh_external_ollama().await;
        preload_model().await;
        return update().await;
    }
    let was_installed = is_installed();
    state().external_models.clear();
    if let Err(message) = install(force_install || !was_installed).await { log::warn(&format!("ollama installation failed: {message}")); return update().await; }
    start().await;
    // The remembered internal model has to exist even when the runtime was installed before: the external mode
    // deletes the model files but keeps the runtime.
    if let Err(message) = pull_configured_model().await { log::warn(&format!("ollama model download failed: {message}")); }
    preload_model().await;
    update().await
}

// --- requests --------------------------------------------------------------------------------------------------

/// Adds `options.num_ctx` unless it is 0 or the request has one.
pub fn with_context_size(mut body: Value, context_size: u64) -> Value {
    let has_own = models::normalize_context_size(body.pointer("/options/num_ctx").unwrap_or(&Value::Null)) > 0;
    if context_size == 0 || has_own { return body; }
    let Some(map) = body.as_object_mut() else { return body };
    let options = map.entry("options").or_insert_with(|| json!({}));
    if !options.is_object() { *options = json!({}); }
    options["num_ctx"] = json!(context_size);
    body
}

async fn effective_context(model: &str) -> u64 {
    let section = config::get().await;
    effective_context_size(&section, if is_external(&section) { 0 } else { models::read_tiers().map_or(0, |tiers| models::context_size_of(&models::recommendations(&tiers, models::ram_mib()), model)) })
}

/// A cold load reads the whole model from disk; the same limit as Ollama's own `OLLAMA_LOAD_TIMEOUT`.
const EXTERNAL_PRELOAD_TIMEOUT: Duration = Duration::from_secs(300);

/// The running preload of the external model.
static EXTERNAL_PRELOAD: Mutex<Option<tokio::task::JoinHandle<()>>> = Mutex::new(None);

/// Dropping the request makes Ollama give up the load; its late result must not reach the state either.
fn cancel_external_preload() {
    if let Some(task) = EXTERNAL_PRELOAD.lock().unwrap_or_else(|e| e.into_inner()).take() { task.abort(); }
}

/// Loads the model with the context size of the chat requests, otherwise Ollama reloads it on the first real request.
/// An external model loads in the background: neither the boot nor a panel request waits for another machine.
async fn preload_model() {
    cancel_external_preload();
    let section = config::get().await;
    if is_external_openai(&section) { return; }
    let model = config::text(&section, "model");
    if model.is_empty() { return; }
    let external = is_external_ollama(&section);
    if external {
        // The refresh before has already reported why the server is not reachable.
        if !state().running { return; }
        let known = state().external_models.clone();
        if !known.is_empty() && !known.contains(&model) { log::warn(&format!("configured external ollama model is not available: {model}")); return; }
    }
    let body = with_context_size(json!({"model": model, "prompt": "", "stream": false, "keep_alive": -1}), effective_context(&model).await);
    if !external { load_model(section, model, body, false).await; return; }
    let task = runtime::spawn(load_model(section, model, body, true));
    if let Some(previous) = EXTERNAL_PRELOAD.lock().unwrap_or_else(|e| e.into_inner()).replace(task) { previous.abort(); }
}

async fn load_model(section: Value, model: String, body: Value, external: bool) {
    let kind = if external { "external" } else { "internal" };
    log::regular(&format!("preload {kind} ollama model {model}"));
    let result = match Api::ollama(&section) { Ok(api) => api.post("/api/generate", &body, Some(if external { EXTERNAL_PRELOAD_TIMEOUT } else { Duration::ZERO })).await, Err(message) => Err(message) };
    match result {
        Ok(_) => { { let mut state = state(); state.running = true; state.error.clear(); } log::success(&format!("{kind} ollama model {model} is loaded")); }
        Err(message) => {
            // The server itself is reachable (it was just asked for its models), only this model is not loaded.
            set_error(&message);
            // Preloading is an optimization: a failure must not end the startup, the next real request may work.
            log::notice(&format!("ollama preload skipped for {kind} model {model}: {message}"));
        }
    }
    emit_update();
}

fn names(list: &Value, keys: &[&str]) -> Vec<String> {
    list.as_array().into_iter().flatten().filter_map(|entry| keys.iter().find_map(|key| entry.get(*key).filter(|v| !v.is_null())).map(|v| js::to_string(v).trim().to_owned())).filter(|name| !name.is_empty()).collect()
}

async fn refresh_external_ollama() {
    let section = config::get().await;
    if !is_external_ollama(&section) { return; }
    let result = match Api::ollama(&section) { Ok(api) => api.get("/api/tags", Some(Duration::from_secs(5))).await, Err(message) => Err(message) };
    match result {
        Ok(response) => { let mut state = state(); state.external_models = names(response.get("models").unwrap_or(&Value::Null), &["name", "model"]); state.running = true; state.error.clear(); }
        Err(message) => {
            { let mut state = state(); state.external_models.clear(); state.running = false; state.error = message.clone(); }
            log::warn(&format!("external ollama is not reachable: {message}"));
        }
    }
    emit_update();
}

/// `/v1/models` of the URL as configured: a base URL that already ends with `/v1` is not doubled.
fn openai_path(section: &Value, path: &str) -> String {
    let base = config::text(section.get("external_openai").unwrap_or(&Value::Null), "url").trim_end_matches('/').to_owned();
    let path = if path.starts_with('/') { path.to_owned() } else { format!("/{path}") };
    if base.to_lowercase().ends_with("/v1") && path.to_lowercase().starts_with("/v1") { path[3..].to_owned() } else { path }
}

async fn refresh_external_openai() {
    let section = config::get().await;
    if !is_external_openai(&section) { return; }
    let result = match Api::openai(&section) { Ok(api) => api.get(&openai_path(&section, "/v1/models"), Some(Duration::from_secs(5))).await, Err(message) => Err(message) };
    match result {
        Ok(response) => { let mut state = state(); state.external_models = names(response.get("data").unwrap_or(&Value::Null), &["id", "name"]); state.running = true; state.error.clear(); }
        Err(message) => {
            { let mut state = state(); state.external_models.clear(); state.running = false; state.error = message.clone(); }
            log::warn(&format!("OpenAI-compatible API is not reachable: {message}"));
        }
    }
    emit_update();
}

async fn unload_external_model() {
    cancel_external_preload();
    let section = config::get().await;
    if !is_external_ollama(&section) { return; }
    let model = config::text(&section, "model");
    if model.is_empty() { return; }
    log::regular(&format!("unload external ollama model {model}"));
    let result = match Api::ollama(&section) { Ok(api) => api.post("/api/generate", &json!({"model": model, "keep_alive": 0}), Some(NON_CHAT_TIMEOUT)).await, Err(message) => Err(message) };
    match result {
        Ok(_) => log::success(&format!("external ollama model {model} is unloaded")),
        Err(message) => log::warn(&format!("failed to unload external ollama model {model}: {message}")),
    }
}

async fn installed_model_names(api: &Api) -> Result<Vec<String>, String> {
    Ok(names(api.get("/api/tags", None).await?.get("models").unwrap_or(&Value::Null), &["name", "model"]))
}

/// `/api/pull` streams one JSON object per line; every layer has its own byte counts.
async fn pull_model(model: &str, from: f64, to: f64) -> Result<(), String> {
    set_progress(Some(progress("preparing", &[("percent", json!(from)), ("model", json!(model))])));
    let api = Api::ollama(&config::get().await)?;
    let mut layers: Vec<(String, f64, f64)> = Vec::new();
    let mut pull_error = String::new();
    let model_name = model.to_owned();
    let mut handle = |line: &str| {
        if line.trim().is_empty() { return; }
        let Ok(entry) = serde_json::from_str::<Value>(line) else { return };
        if let Some(error) = entry.get("error").filter(|v| js::truthy(v)) { pull_error = js::to_string(error); return; }
        let status = entry.get("status").filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default();
        let digest = entry.get("digest").filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default();
        let layer_total = entry.get("total").map_or(f64::NAN, js::to_number);
        if !digest.is_empty() && layer_total.is_finite() && layer_total > 0.0 {
            let completed = entry.get("completed").map(js::to_number).filter(|n| n.is_finite() && *n != 0.0).unwrap_or(0.0).min(layer_total);
            match layers.iter_mut().find(|(known, _, _)| *known == digest) { Some(layer) => { layer.1 = layer_total; layer.2 = completed; } None => layers.push((digest, layer_total, completed)) }
            let (total, done) = layers.iter().fold((0.0, 0.0), |(total, done), layer| (total + layer.1, done + layer.2));
            set_progress(Some(progress("downloading", &[("percent", json!(scale_percent(done / total * 100.0, from, to))), ("completed", js::number(done)), ("total", js::number(total)), ("unit", json!("bytes")), ("model", json!(model_name)), ("message", json!(status))])));
            return;
        }
        let lower = status.to_lowercase();
        if lower.starts_with("pulling manifest") { set_progress(Some(progress("preparing", &[("percent", json!(from)), ("model", json!(model_name)), ("message", json!(status))]))); return; }
        if ["verifying", "writing", "removing", "success"].iter().any(|prefix| lower.starts_with(prefix)) { set_progress(Some(progress("verifying", &[("percent", json!(to)), ("model", json!(model_name)), ("message", json!(status))]))); }
    };
    api.stream_lines("/api/pull", &json!({"model": model, "stream": true}), &mut handle).await?;
    if pull_error.is_empty() { Ok(()) } else { Err(pull_error) }
}

async fn pull_configured_model() -> Result<(), String> {
    let section = config::get().await;
    if is_external(&section) { return Ok(()); }
    let model = config::text(&section, "model");
    if model.is_empty() { return Ok(()); }
    if installed_model_names(&Api::ollama(&section)?).await?.contains(&model) { log::regular(&format!("ollama model {model} is already installed")); return Ok(()); }
    { let mut state = state(); state.changing_model = true; state.error.clear(); }
    emit_update();
    log::regular(&format!("download configured ollama model {model}"));
    let result = pull_model(&model, 0.0, 100.0).await;
    match &result { Ok(()) => log::success(&format!("ollama model {model} is ready")), Err(message) => set_error(message) }
    state().changing_model = false;
    set_progress(None);
    result
}


// --- actions -------------------------------------------------------------------------------------------------------

/// Startup (TS boot stage `starting_ollama`) and settings reload.
pub async fn init() {
    config::ensure_default().await;
    sync(false).await;
}

fn answer(result: Result<Value, String>, fallback: &str) -> Value { result.unwrap_or_else(|message| json!({"error": if message.is_empty() { fallback.to_owned() } else { message }})) }

pub async fn toggle(enabled: bool) -> Result<Value, String> {
    let previous = config::set_enabled(enabled).await?;
    Ok(sync(enabled && !previous).await)
}

/// `ollama/external`: the provider that is left is stopped before the settings change.
pub async fn set_external(request: config::External) -> Result<Value, String> {
    let section = config::get().await;
    let plan = config::plan_external(&section, &request)?;
    if plan.mode_changed && plan.enabled { stop().await; }
    config::apply_external(&request).await?;
    sync(false).await;
    Ok(json!({"success": true}))
}

pub async fn change_context_size(value: &Value) -> Result<Value, String> {
    let automatic = value.is_null() || js::to_string(value).trim().is_empty() || js::to_number(value) == 0.0;
    let size = if automatic { 0.0 } else { js::to_number(value) };
    if !automatic && !(size.fract() == 0.0 && size >= models::MIN_CONTEXT_SIZE as f64 && size <= models::MAX_CONTEXT_SIZE as f64) {
        return Err(format!("context size must be an integer between {} and {}, or 0 for automatic", models::MIN_CONTEXT_SIZE, models::MAX_CONTEXT_SIZE));
    }
    let previous = effective_context(&config::text(&config::get().await, "model")).await;
    config::set_context_size(size).await?;
    // The model is reloaded with the new num_ctx, so the next request is fast.
    let section = config::get().await;
    if is_enabled(&section) && state().running && effective_context(&config::text(&section, "model")).await != previous { preload_model().await; }
    emit_update();
    Ok(update().await)
}

pub fn register_apis() -> Result<(), String> {
    let field = |data: &Value, key: &str| data.get(key).cloned().unwrap_or(Value::Null);
    register(FnApi::post("ollama/toggle", "ollama_toggle", |data| async move { answer(toggle(data.get("enabled").is_some_and(js::truthy)).await, "failed to toggle ollama") }))?;
    register(FnApi::post("ollama/restart", "ollama_restart", |_| async { answer(restart().await, "failed to restart ollama") }))?;
    register(FnApi::post("ollama/changemodel", "ollama_change_model", |data| async move { answer(chat::change_model(&data.get("model").filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default()).await, "failed to change ollama model") }))?;
    register(FnApi::post("ollama/direct", "ollama_direct", |data| async move { chat::direct_request(&data).await.unwrap_or_else(|message| json!({"error": if message.is_empty() { "ollama request failed".to_owned() } else { message }})) }))?;
    register(FnApi::post("ollama/vulkan/install", "ollama_vulkan_install", |_| async { answer(vulkan::install_extension().await, "failed to install the vulkan extension") }))?;
    register(FnApi::post("ollama/external", "ollama_external", |data| async move {
        let request = config::External {
            external: data.get("external").is_some_and(js::truthy),
            provider: if data.get("provider").and_then(Value::as_str) == Some("openai") { "openai" } else { "ollama" }.into(),
            url: Some(data.get("external_url").filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default()),
            api_key: data.get("api_key").filter(|v| !v.is_null()).map(js::to_string),
            clear_api_key: data.get("clear_api_key") == Some(&json!(true)),
        };
        answer(set_external(request).await, "failed to configure external AI provider")
    }))?;
    register(FnApi::post("ollama/contextsize", "ollama_context_size", move |data| async move {
        let value = [field(&data, "context_size"), field(&data, "contextSize")].into_iter().find(|v| !v.is_null()).unwrap_or(Value::Null);
        answer(change_context_size(&value).await, "failed to change ollama context size")
    }))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn settings_are_saved_migrated_and_the_api_key_never_reaches_the_panels() {
        use crate::config::integrations::{TEST_PATH, TEST_SERIAL};
        let _serial = TEST_SERIAL.lock().await;
        let path = std::env::temp_dir().join(format!("streambot-ollama-doc-{}.json", uuid::Uuid::new_v4()));
        *TEST_PATH.lock().unwrap() = Some(path.clone());
        std::fs::write(&path, json!({"twitch": {"keep": true}, "ollama": {"enabled": true, "external": true, "model": "llama3", "external_url": "http://box:11434/", "api_key": "sk-secret"}}).to_string()).unwrap();

        // The old format is migrated when it is read; nothing else of the document changes.
        let panel = update().await;
        assert_eq!((panel["external_url"].clone(), panel["has_api_key"].clone(), panel["model"].clone()), (json!("http://box:11434/"), json!(true), json!("llama3")));
        assert!(!panel.to_string().contains("sk-secret"));
        let stored: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!((stored["twitch"].clone(), stored["ollama"]["external_ollama"]["api_key"].clone(), stored["ollama"].get("api_key").cloned()), (json!({"keep": true}), json!("sk-secret"), None));

        // Leaving the external mode brings back the model of the managed one; the key stays remembered for the provider.
        let request = config::External { external: false, provider: "ollama".into(), url: None, api_key: None, clear_api_key: false };
        assert!(config::plan_external(&config::get().await, &request).unwrap().enabled);
        config::apply_external(&request).await.unwrap();
        let section = config::get().await;
        assert_eq!((section["external"].clone(), section["model"].clone(), section["external_ollama"]["api_key"].clone(), section["external_ollama"]["url"].clone()), (json!(false), json!(""), json!("sk-secret"), json!("http://box:11434")));
        assert_eq!(config::set_enabled(false).await.unwrap(), true);
        config::set_model(" gemma3:1b ").await.unwrap();
        config::set_context_size(4096.7).await.unwrap();
        let section = config::get().await;
        assert_eq!((section["model"].clone(), section["internal_model"].clone(), section["context_size"].clone(), section["enabled"].clone()), (json!("gemma3:1b"), json!("gemma3:1b"), json!(4096), json!(false)));
        assert_eq!(change_context_size(&json!(100)).await.unwrap_err(), "context size must be an integer between 512 and 131072, or 0 for automatic");
        assert_eq!(change_context_size(&json!("")).await.unwrap()["context_size"], 0);
        *TEST_PATH.lock().unwrap() = None;
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_effective_context_size_prefers_the_user_value_and_skips_external_servers() {
        let own = json!({"context_size": 2048, "external": false});
        assert_eq!(effective_context_size(&own, 4096), 2048);
        assert_eq!(effective_context_size(&json!({"context_size": 0}), 4096), 4096);
        assert_eq!(effective_context_size(&json!({"external": true, "external_provider": "openai", "context_size": 2048}), 0), 0);
        assert_eq!(effective_context_size(&json!({"external": true, "context_size": 1024}), 0), 1024);
    }

    #[test]
    fn the_tests_never_work_on_the_real_install() {
        assert!(root().starts_with(std::env::temp_dir()), "{}", root().display());
    }

    #[test]
    fn the_context_size_is_added_unless_the_request_has_one() {
        assert_eq!(with_context_size(json!({"model": "m"}), 4096), json!({"model": "m", "options": {"num_ctx": 4096}}));
        assert_eq!(with_context_size(json!({"model": "m", "options": {"num_ctx": 100, "temperature": 1}}), 4096), json!({"model": "m", "options": {"num_ctx": 100, "temperature": 1}}));
        assert_eq!(with_context_size(json!({"options": {"temperature": 1}}), 4096), json!({"options": {"temperature": 1, "num_ctx": 4096}}));
        assert_eq!(with_context_size(json!({"model": "m"}), 0), json!({"model": "m"}));
    }

    #[test]
    fn an_openai_base_url_with_v1_is_not_doubled() {
        let with_v1 = json!({"external_openai": {"url": "https://api.example/v1/"}});
        let without = json!({"external_openai": {"url": "https://api.example"}});
        assert_eq!((openai_path(&with_v1, "/v1/models"), openai_path(&without, "/v1/models"), openai_path(&with_v1, "v1/chat/completions")), ("/models".to_owned(), "/v1/models".to_owned(), "/chat/completions".to_owned()));
    }

    struct Sandbox { path: std::path::PathBuf }
    impl Sandbox {
        fn new(section: Value) -> Self {
            let path = std::env::temp_dir().join(format!("streambot-ollama-doc-{}.json", uuid::Uuid::new_v4()));
            std::fs::write(&path, json!({"ollama": section}).to_string()).unwrap();
            *crate::config::integrations::TEST_PATH.lock().unwrap() = Some(path.clone());
            *state() = State::default();
            Self { path }
        }
    }
    impl Drop for Sandbox { fn drop(&mut self) { cancel_external_preload(); *crate::config::integrations::TEST_PATH.lock().unwrap() = None; *client::LOCAL_OVERRIDE.lock().unwrap() = None; *state() = State::default(); let _ = std::fs::remove_file(&self.path); } }

    #[tokio::test]
    async fn an_external_ollama_is_listed_preloaded_and_its_key_stays_out_of_errors() {
        let _serial = crate::config::integrations::TEST_SERIAL.lock().await;
        let server = client::fake::serve(vec![(200, "application/json", json!({"models": [{"name": "llama3"}, {"model": "gemma3:1b"}, {}]}).to_string()), (200, "application/json", "{}".into())]).await;
        let _sandbox = Sandbox::new(json!({"enabled": true, "external": true, "external_provider": "ollama", "model": "llama3", "external_ollama": {"url": format!("{}/", server.url), "api_key": "sk-secret", "model": "llama3"}}));
        sync(false).await;
        finish_external_preload().await;
        {
            let state = state();
            assert_eq!((state.external_models.clone(), state.running, state.error.clone()), (vec!["llama3".to_owned(), "gemma3:1b".to_owned()], true, String::new()));
        }
        let requests = server.requests.lock().unwrap().clone();
        assert!(requests[0].starts_with("GET /api/tags") && requests[0].to_lowercase().contains("authorization: bearer sk-secret"), "{}", requests[0]);
        assert!(requests[1].starts_with("POST /api/generate") && requests[1].contains("\"keep_alive\":-1") && requests[1].contains("\"model\":\"llama3\""), "{}", requests[1]);
        // The panel only learns that a key exists.
        assert!(!update().await.to_string().contains("sk-secret"));
    }

    async fn finish_external_preload() {
        let task = EXTERNAL_PRELOAD.lock().unwrap().take().expect("a running preload");
        task.await.unwrap();
    }

    /// Lists `llama3` at once and answers `/api/generate` after `load_time`.
    async fn serve_slow_load(load_time: Duration) -> String {
        use axum::{routing::{get, post}, Json, Router};
        let app = Router::new()
            .route("/api/tags", get(|| async { Json(json!({"models": [{"name": "llama3"}]})) }))
            .route("/api/generate", post(move || async move { tokio::time::sleep(load_time).await; Json(json!({})) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }

    fn external_section(url: &str) -> Value { json!({"enabled": true, "external": true, "external_provider": "ollama", "model": "llama3", "external_ollama": {"url": url, "model": "llama3"}}) }

    #[tokio::test]
    async fn a_slow_external_model_load_neither_blocks_nor_times_out() {
        let _serial = crate::config::integrations::TEST_SERIAL.lock().await;
        let url = serve_slow_load(NON_CHAT_TIMEOUT + Duration::from_millis(500)).await;
        let _sandbox = Sandbox::new(external_section(&url));
        tokio::time::timeout(Duration::from_secs(3), sync(false)).await.expect("sync waits for the model");
        assert!(state().running);
        finish_external_preload().await;
        let state = state();
        assert_eq!((state.running, state.error.clone()), (true, String::new()));
    }

    #[tokio::test]
    async fn a_failed_external_load_keeps_the_server_online_and_shows_the_error() {
        let _serial = crate::config::integrations::TEST_SERIAL.lock().await;
        let server = client::fake::serve(vec![(200, "application/json", json!({"models": [{"name": "llama3"}]}).to_string()), (500, "application/json", json!({"error": "out of memory"}).to_string())]).await;
        let _sandbox = Sandbox::new(external_section(&server.url));
        sync(false).await;
        finish_external_preload().await;
        let panel = update().await;
        assert_eq!((panel["running"].clone(), panel["error"].clone(), panel["models"].clone()), (json!(true), json!("out of memory"), json!(["llama3"])));
    }

    #[tokio::test]
    async fn a_model_change_does_not_hide_that_the_external_server_is_unreachable() {
        let _serial = crate::config::integrations::TEST_SERIAL.lock().await;
        let _sandbox = Sandbox::new(external_section("http://127.0.0.1:9"));
        let panel = chat::change_model("gemma3").await.unwrap();
        assert_eq!((panel["model"].clone(), panel["running"].clone()), (json!("gemma3"), json!(false)));
        assert_ne!(panel["error"], "");
    }

    #[tokio::test]
    async fn a_running_external_preload_is_cancelled_by_the_next_one() {
        let _serial = crate::config::integrations::TEST_SERIAL.lock().await;
        let url = serve_slow_load(Duration::from_secs(60)).await;
        let _sandbox = Sandbox::new(external_section(&url));
        sync(false).await;
        let first = EXTERNAL_PRELOAD.lock().unwrap().as_ref().unwrap().abort_handle();
        sync(false).await;
        let second = EXTERNAL_PRELOAD.lock().unwrap().as_ref().unwrap().abort_handle();
        cancel_external_preload();
        tokio::time::timeout(Duration::from_secs(2), async { while !(first.is_finished() && second.is_finished()) { tokio::time::sleep(Duration::from_millis(5)).await; } }).await.expect("both preloads end");
        assert_eq!(state().error, "");
    }

    #[tokio::test]
    async fn an_unreachable_external_server_is_not_asked_to_load_a_model() {
        let _serial = crate::config::integrations::TEST_SERIAL.lock().await;
        let server = client::fake::serve(vec![(404, "text/plain", "404 page not found".into())]).await;
        let _sandbox = Sandbox::new(external_section(&server.url));
        sync(false).await;
        assert!(EXTERNAL_PRELOAD.lock().unwrap().is_none());
        assert_eq!(server.requests.lock().unwrap().len(), 1);
        assert_eq!(state().error, "Request failed with status code 404");
    }

    #[tokio::test]
    async fn errors_use_the_servers_message_and_never_the_key() {
        let _serial = crate::config::integrations::TEST_SERIAL.lock().await;
        let server = client::fake::serve(vec![(401, "application/json", json!({"error": "invalid api key"}).to_string()), (500, "text/plain", "boom".into())]).await;
        let _sandbox = Sandbox::new(json!({"enabled": true, "external": true, "external_provider": "ollama", "external_ollama": {"url": server.url, "api_key": "sk-secret"}}));
        refresh_external_ollama().await;
        assert_eq!(state().error, "invalid api key");
        let api = Api::ollama(&config::get().await).unwrap();
        assert_eq!(api.get("/api/tags", None).await.unwrap_err(), "Request failed with status code 500");
        // A dead port: the text names the URL but not the key.
        let dead = Api::ollama(&json!({"external": true, "external_provider": "ollama", "external_ollama": {"url": "http://user:pw@127.0.0.1:9/x", "api_key": "sk-secret"}})).unwrap();
        let error = dead.get("/api/tags?token=abc", Some(Duration::from_secs(2))).await.unwrap_err();
        assert!(!error.contains("sk-secret") && !error.contains("pw@") && !error.contains("abc"), "{error}");
    }

    #[tokio::test]
    async fn a_pull_reports_the_bytes_of_all_layers_and_fails_with_the_servers_error() {
        let _serial = crate::config::integrations::TEST_SERIAL.lock().await;
        let lines = [json!({"status": "pulling manifest"}), json!({"status": "pulling a", "digest": "a", "total": 100, "completed": 50}), json!({"status": "pulling b", "digest": "b", "total": 300, "completed": 150}),
            json!({"status": "pulling a", "digest": "a", "total": 100, "completed": 100}), json!({"status": "verifying sha256 digest"})];
        let body = lines.iter().map(|line| line.to_string()).collect::<Vec<_>>().join("\n");
        let server = client::fake::serve(vec![(200, "application/x-ndjson", body), (200, "application/x-ndjson", json!({"error": "pull model manifest: file does not exist"}).to_string())]).await;
        let _sandbox = Sandbox::new(json!({"enabled": true}));
        *client::LOCAL_OVERRIDE.lock().unwrap() = Some(server.url.clone());
        pull_model("gemma3:1b", 5.0, 95.0).await.unwrap();
        let shown = state().progress.clone().unwrap();
        assert_eq!((shown["stage"].clone(), shown["message"].clone()), (json!("verifying"), json!("verifying sha256 digest")));
        assert_eq!(pull_model("nope", 0.0, 100.0).await.unwrap_err(), "pull model manifest: file does not exist");
    }

    #[tokio::test]
    async fn waiting_for_the_server_succeeds_once_it_answers_and_gives_up_after_the_timeout() {
        let _serial = crate::config::integrations::TEST_SERIAL.lock().await;
        let server = client::fake::serve(vec![(200, "application/json", "{\"models\": []}".into())]).await;
        let _sandbox = Sandbox::new(json!({"enabled": true}));
        *client::LOCAL_OVERRIDE.lock().unwrap() = Some(server.url.clone());
        wait_for_ollama(Duration::from_secs(5)).await.unwrap();
        *client::LOCAL_OVERRIDE.lock().unwrap() = Some("http://127.0.0.1:9".into());
        assert_eq!(wait_for_ollama(Duration::from_millis(600)).await.unwrap_err(), "ollama server did not become ready");
    }
}
