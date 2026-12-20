//! Ollama and the other AI providers (TS OllamaHelper): the integration settings, the panel's
//! `notify_ollama_update`, and the `ollama/*` APIs. The managed Ollama process, model downloads and the
//! chat requests are in the sibling modules.
pub mod config;
pub mod models;

use crate::{abstracts::api::FnApi, internal::runtime, macros::js, server::{apis::register, registry}};
use serde_json::{json, Map, Value};
use std::sync::{LazyLock, Mutex, MutexGuard};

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

pub fn root() -> std::path::PathBuf { std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share/streambot/ollama") }
fn binary() -> std::path::PathBuf { root().join("bin/ollama") }
pub fn is_installed() -> bool { binary().exists() }

fn provider_of(section: &Value) -> &'static str { if section.get("external_provider").and_then(Value::as_str) == Some("openai") { "openai" } else { "ollama" } }
fn is_external(section: &Value) -> bool { section.get("external").is_some_and(js::truthy) }
fn is_enabled(section: &Value) -> bool { section.get("enabled").is_some_and(js::truthy) }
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
pub fn emit_update() { runtime::spawn(async { registry::notify("notify_ollama_update", update().await); }); }

/// Brings the process in line with the settings (TS `syncOllamaIntegration`).
/// PORT-LINK(ollama-process): install, start, model download and preload follow with the process module.
pub async fn sync(_force_install: bool) -> Value {
    if !is_enabled(&config::get().await) { state().external_models.clear(); }
    emit_update();
    update().await
}

/// TS `stopOllama`. PORT-LINK(ollama-process)
async fn stop() {}

/// Startup (TS boot stage `starting_ollama`).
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
    config::set_context_size(size).await?;
    // PORT-LINK(ollama-process): the model is reloaded with the new num_ctx when the effective size changed.
    emit_update();
    Ok(update().await)
}

pub fn register_apis() -> Result<(), String> {
    let field = |data: &Value, key: &str| data.get(key).cloned().unwrap_or(Value::Null);
    register(FnApi::post("ollama/toggle", "ollama_toggle", |data| async move { answer(toggle(js::truthy(&data.get("enabled").cloned().unwrap_or(Value::Null))).await, "failed to toggle ollama") }))?;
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
}
