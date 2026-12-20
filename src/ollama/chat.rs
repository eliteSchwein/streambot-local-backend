//! Requests to the configured AI provider (TS OllamaHelper `directOllamaRequest`, `aiChatRequest`,
//! `changeOllamaModel`).
use super::{client::{Api, NON_CHAT_TIMEOUT}, config, effective_context, emit_update, installed_model_names, is_enabled, is_external, is_external_openai, openai_path, preload_model, pull_model, refresh_external_ollama, refresh_external_openai, remove_internal, restart, set_error, set_progress, progress, start, state, unload_external_model, update, with_context_size};
use crate::{internal::log, macros::js, update::progress::scale_percent};
use reqwest::Method;
use serde_json::{json, Value};
use std::time::Duration;

/// `Number(timeout)` in milliseconds when it is a positive number.
fn timeout_of(value: &Value) -> Option<Duration> {
    let ms = js::to_number(value);
    (ms.is_finite() && ms > 0.0).then(|| Duration::from_millis(ms as u64))
}

/// TS `directOllamaRequest`: any `/api/*` call to Ollama.
pub async fn direct_request(data: &Value) -> Result<Value, String> {
    if !is_enabled(&config::get().await) { return Err("ollama integration is disabled".into()); }
    start().await;
    let section = config::get().await;
    if is_external_openai(&section) { return Err("raw ollama requests are not available for OpenAI-compatible providers".into()); }

    let field = |keys: &[&str]| keys.iter().find_map(|key| data.get(*key).filter(|v| !v.is_null())).cloned();
    let raw_path = field(&["path", "endpoint"]).map(|v| js::to_string(&v).trim().to_owned()).unwrap_or_default();
    if raw_path.is_empty() { return Err("path is required".into()); }
    let path = if raw_path.starts_with('/') { raw_path } else { format!("/{raw_path}") };
    if !path.starts_with("/api/") { return Err("only /api/* ollama paths are allowed".into()); }
    let method_name = field(&["method"]).map(|v| js::to_string(&v)).unwrap_or_else(|| "POST".into()).to_uppercase();
    if !["GET", "POST", "PUT", "PATCH", "DELETE"].contains(&method_name.as_str()) { return Err(format!("unsupported method: {method_name}")); }
    let method = Method::from_bytes(method_name.as_bytes()).map_err(|error| error.to_string())?;

    let mut body = field(&["data", "body"]);
    if let Some(Value::Object(map)) = body.as_mut().filter(|_| path == "/api/chat" || path == "/api/generate") {
        map.insert("think".into(), json!(false));
        map.insert("keep_alive".into(), json!(-1));
        let model = map.get("model").filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default();
        let context = effective_context(model.trim()).await;
        body = Some(with_context_size(Value::Object(std::mem::take(map)), context));
    }
    let timeout = timeout_of(data.get("timeout").unwrap_or(&Value::Null)).unwrap_or(if path == "/api/chat" { Duration::ZERO } else { NON_CHAT_TIMEOUT });
    Api::ollama(&section)?.request(method, &path, data.get("params"), body.as_ref(), Some(timeout)).await
}

/// TS `aiChatRequest`: `{content, raw}`.
pub async fn ai_chat(messages: &[Value], timeout_ms: f64, context_size: u64) -> Result<Value, String> {
    let section = config::get().await;
    if !is_enabled(&section) { return Err("AI integration is disabled".into()); }
    let model = config::text(&section, "model");
    if model.is_empty() { return Err("AI integration has no model configured".into()); }
    let timeout = timeout_of(&json!(timeout_ms)).unwrap_or(Duration::ZERO);

    if is_external_openai(&section) {
        refresh_external_openai().await;
        let api = Api::openai(&section)?;
        let response = api.post(&openai_path(&section, "/v1/chat/completions"), &json!({"model": model, "messages": messages, "stream": false}), Some(timeout)).await?;
        let content = response.pointer("/choices/0/message/content").filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default();
        return Ok(json!({"content": content, "raw": response}));
    }
    // A per-request context size overrides the configured one; without it the configured/recommended size is applied.
    let body = with_context_size(json!({"model": model, "messages": messages, "stream": false, "keep_alive": -1}), context_size);
    let response = direct_request(&json!({"path": "/api/chat", "method": "POST", "timeout": timeout_ms, "data": body})).await?;
    let content = response.pointer("/message/content").filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default();
    Ok(json!({"content": content, "raw": response}))
}

/// TS `changeOllamaModel`.
pub async fn change_model(model: &str) -> Result<Value, String> {
    let model = model.trim().to_owned();
    if model.is_empty() { return Err("model is required".into()); }
    let section = config::get().await;
    if !is_enabled(&section) { return Err("ollama integration is disabled".into()); }

    if is_external(&section) {
        remove_internal().await;
        let openai = is_external_openai(&section);
        if openai { refresh_external_openai().await; } else { refresh_external_ollama().await; }
        let known = state().external_models.clone();
        if !known.is_empty() && !known.contains(&model) {
            return Err(if openai { format!("model is not available on OpenAI-compatible server: {model}") } else { format!("ollama model is not available on external server: {model}") });
        }
        if !openai {
            let previous = config::text(&config::get().await, "model");
            if !previous.is_empty() && previous != model { unload_external_model().await; }
        }
        config::set_model(&model).await?;
        if !openai { preload_model().await; }
        { let mut state = state(); state.running = true; state.error.clear(); }
        emit_update();
        return Ok(update().await);
    }

    { let mut state = state(); state.changing_model = true; state.error.clear(); }
    set_progress(Some(progress("preparing", &[("model", json!(model))])));
    let result = async {
        start().await;
        let api = Api::ollama(&config::get().await)?;
        let installed = installed_model_names(&api).await?;
        for (index, name) in installed.iter().enumerate() {
            log::regular(&format!("delete ollama model {name}"));
            set_progress(Some(progress("removing", &[("percent", json!(scale_percent(index as f64 / installed.len() as f64 * 100.0, 0.0, 5.0))), ("model", json!(model)), ("message", json!(name))])));
            api.request(Method::DELETE, "/api/delete", None, Some(&json!({"model": name})), None).await?;
        }
        log::regular(&format!("download ollama model {model}"));
        pull_model(&model, 5.0, 95.0).await?;
        config::set_model(&model).await?;
        // Restart + preload, duration unknown.
        set_progress(Some(progress("loading", &[("model", json!(model))])));
        restart().await
    }.await;
    if let Err(message) = &result { set_error(message); }
    state().changing_model = false;
    set_progress(None);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::integrations::{TEST_PATH, TEST_SERIAL}, ollama::{client::{self, fake}, models}};

    struct Sandbox(std::path::PathBuf);
    impl Sandbox {
        fn new(section: Value) -> Self {
            let path = std::env::temp_dir().join(format!("streambot-ollama-chat-{}.json", uuid::Uuid::new_v4()));
            std::fs::write(&path, json!({"ollama": section}).to_string()).unwrap();
            *TEST_PATH.lock().unwrap() = Some(path.clone());
            *state() = Default::default();
            Self(path)
        }
    }
    impl Drop for Sandbox { fn drop(&mut self) { *TEST_PATH.lock().unwrap() = None; *client::LOCAL_OVERRIDE.lock().unwrap() = None; *state() = Default::default(); let _ = std::fs::remove_file(&self.0); } }

    #[tokio::test]
    async fn direct_requests_are_limited_to_the_api_and_get_the_chat_defaults() {
        let _serial = TEST_SERIAL.lock().await;
        let server = fake::serve(vec![(200, "application/json", json!({"models": []}).to_string()), (200, "application/json", json!({"message": {"content": "hi"}}).to_string())]).await;
        let _sandbox = Sandbox::new(json!({"enabled": true, "external": true, "external_provider": "ollama", "model": "m", "context_size": 2048, "external_ollama": {"url": server.url, "model": "m"}}));
        assert_eq!(direct_request(&json!({"path": "tags"})).await.unwrap_err(), "only /api/* ollama paths are allowed");
        assert_eq!(direct_request(&json!({})).await.unwrap_err(), "path is required");
        assert_eq!(direct_request(&json!({"path": "/api/x", "method": "trace"})).await.unwrap_err(), "unsupported method: TRACE");
        let answer = ai_chat(&[json!({"role": "user", "content": "hello"})], 0.0, 0).await.unwrap();
        assert_eq!(answer["content"], "hi");
        let requests = server.requests.lock().unwrap().clone();
        let chat = requests.iter().find(|request| request.starts_with("POST /api/chat")).expect("a chat request");
        let body: Value = serde_json::from_str(chat.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!((body["think"].clone(), body["keep_alive"].clone(), body["options"]["num_ctx"].clone(), body["stream"].clone(), body["model"].clone()), (json!(false), json!(-1), json!(2048), json!(false), json!("m")));
    }

    #[tokio::test]
    async fn an_openai_provider_gets_the_chat_completion_and_the_v1_prefix_is_not_doubled() {
        let _serial = TEST_SERIAL.lock().await;
        let server = fake::serve(vec![(200, "application/json", json!({"data": [{"id": "gpt"}]}).to_string()), (200, "application/json", json!({"choices": [{"message": {"content": "pong"}}]}).to_string())]).await;
        let _sandbox = Sandbox::new(json!({"enabled": true, "external": true, "external_provider": "openai", "model": "gpt", "external_openai": {"url": format!("{}/v1", server.url), "api_key": "k"}}));
        let answer = ai_chat(&[json!({"role": "user", "content": "ping"})], 0.0, 0).await.unwrap();
        assert_eq!(answer["content"], "pong");
        let requests = server.requests.lock().unwrap().clone();
        assert!(requests[0].starts_with("GET /v1/models ") && requests[1].starts_with("POST /v1/chat/completions "), "{requests:?}");
        assert_eq!(direct_request(&json!({"path": "/api/tags"})).await.unwrap_err(), "raw ollama requests are not available for OpenAI-compatible providers");
    }

    #[tokio::test]
    async fn changing_to_an_unlisted_external_model_is_refused_and_a_listed_one_is_remembered() {
        let _serial = TEST_SERIAL.lock().await;
        let tags = json!({"models": [{"name": "a"}, {"name": "b"}]}).to_string();
        let server = fake::serve(vec![(200, "application/json", tags)]).await;
        let sandbox = Sandbox::new(json!({"enabled": true, "external": true, "external_provider": "ollama", "model": "a", "external_ollama": {"url": server.url, "model": "a"}}));
        assert_eq!(change_model("zzz").await.unwrap_err(), "ollama model is not available on external server: zzz");
        assert_eq!(change_model(" ").await.unwrap_err(), "model is required");
        let panel = change_model("b").await.unwrap();
        assert_eq!(panel["model"], "b");
        let stored: Value = serde_json::from_str(&std::fs::read_to_string(&sandbox.0).unwrap()).unwrap();
        assert_eq!(stored["ollama"]["external_ollama"]["model"], "b");
        assert!(!models::read_tiers().unwrap().is_empty());
    }
}
