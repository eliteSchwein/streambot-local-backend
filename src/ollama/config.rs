//! The `ollama` section of `integrations.json` (TS IntegrationsHelper): defaults, the migration of the
//! old single external server fields, and the setters. The section is a JSON value so unknown keys survive.
use crate::{config::integrations, integrations as view, macros::js};
use serde_json::{json, Map, Value};

pub fn default_section() -> Value {
    json!({"enabled": false, "model": "", "internal_model": "", "external": false, "external_provider": "ollama",
        "external_ollama": {"url": "", "api_key": "", "model": ""}, "external_openai": {"url": "", "api_key": "", "model": ""}})
}

/// `String(value ?? "").trim()`
pub fn text(section: &Value, key: &str) -> String { section.get(key).filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default().trim().to_owned() }

fn provider_key(provider: &str) -> &'static str { if provider == "openai" { "external_openai" } else { "external_ollama" } }

fn provider_config<'a>(section: &'a mut Map<String, Value>, provider: &str) -> &'a mut Map<String, Value> {
    let entry = section.entry(provider_key(provider)).or_insert_with(|| json!({}));
    if !entry.is_object() { *entry = json!({}); }
    entry.as_object_mut().unwrap()
}

/// TS `migrateOllamaIntegration`; returns whether anything changed. A missing key is `undefined` in TS.
pub fn migrate(section: &mut Map<String, Value>) -> bool {
    let mut changed = false;
    let active_model = text(&Value::Object(section.clone()), "model");
    let external = section.get("external").is_some_and(js::truthy);

    if !section.contains_key("internal_model") {
        section.insert("internal_model".into(), json!(if external { String::new() } else { active_model.clone() }));
        changed = true;
    }
    if !matches!(section.get("external_provider").and_then(Value::as_str), Some("ollama" | "openai")) {
        section.insert("external_provider".into(), json!("ollama"));
        changed = true;
    }
    for key in ["external_ollama", "external_openai"] {
        if !section.get(key).is_some_and(js::truthy) { section.insert(key.into(), json!({})); changed = true; }
    }
    // The old single external server becomes the Ollama provider, so existing users keep their server, model and key.
    for (legacy, current) in [("external_url", "url"), ("api_key", "api_key"), ("external_model", "model")] {
        if let Some(value) = section.get(legacy).cloned() {
            let target = provider_config(section, "ollama");
            if !target.contains_key(current) { target.insert(current.into(), json!(js::to_string(&value).trim())); changed = true; }
        }
    }
    let provider = section.get("external_provider").and_then(Value::as_str).unwrap_or("ollama").to_owned();
    if external && !active_model.is_empty() {
        let target = provider_config(section, &provider);
        if target.get("model").map(js::to_string).unwrap_or_default().trim().is_empty() { target.insert("model".into(), json!(active_model)); changed = true; }
    }
    // The legacy fields are not written any more.
    for legacy in ["external_model", "external_url", "api_key"] { if section.remove(legacy).is_some() { changed = true; } }
    changed
}

/// The migrated section; a missing section gives the defaults (not written, like TS `getOllamaIntegration`).
pub async fn get() -> Value {
    let stored = integrations::section("ollama").await;
    let Value::Object(mut section) = stored else { return default_section() };
    if migrate(&mut section) {
        let migrated = Value::Object(section.clone());
        let _ = integrations::update(|document| { document.insert("ollama".into(), migrated); true }).await;
    }
    Value::Object(section)
}

/// TS `ensureDefaultOllamaIntegration`: the section exists after startup.
pub async fn ensure_default() {
    let _ = integrations::update(|document| match document.get_mut("ollama") {
        Some(Value::Object(section)) => migrate(section),
        _ => { document.insert("ollama".into(), default_section()); true }
    }).await;
}

/// Changes the section under the file lock (creating it with the defaults and migrating it first), then tells the panels.
async fn change(apply: impl FnOnce(&mut Map<String, Value>)) -> Result<(), String> {
    integrations::update(|document| {
        let entry = document.entry("ollama").or_insert_with(default_section);
        if !entry.is_object() { *entry = default_section(); }
        let section = entry.as_object_mut().unwrap();
        migrate(section);
        apply(section);
        true
    }).await.map_err(|error| error.to_string())?;
    view::emit_update().await;
    Ok(())
}

/// Returns whether it was enabled before.
pub async fn set_enabled(enabled: bool) -> Result<bool, String> {
    let mut previous = false;
    change(|section| { previous = section.get("enabled").is_some_and(js::truthy); section.insert("enabled".into(), json!(enabled)); }).await?;
    Ok(previous)
}

pub async fn set_model(model: &str) -> Result<(), String> {
    let model = model.trim().to_owned();
    change(|section| {
        section.insert("model".into(), json!(model));
        if section.get("external").is_some_and(js::truthy) {
            let provider = section.get("external_provider").and_then(Value::as_str).unwrap_or("ollama").to_owned();
            provider_config(section, &provider).insert("model".into(), json!(model));
        } else {
            section.insert("internal_model".into(), json!(model));
        }
    }).await
}

/// 0 (or anything that is not a positive number) removes the user-defined size.
pub async fn set_context_size(size: f64) -> Result<(), String> {
    change(|section| if size.is_finite() && size > 0.0 { section.insert("context_size".into(), json!(size.floor() as u64)); } else { section.remove("context_size"); }).await
}

pub struct External { pub external: bool, pub provider: String, pub url: Option<String>, pub api_key: Option<String>, pub clear_api_key: bool }

/// What `set_external` decided; the caller stops the provider that is left before it is applied.
pub struct ExternalChange { pub mode_changed: bool, pub enabled: bool }

/// Validates the request against the stored section (TS `setOllamaExternalIntegration`, first half).
pub fn plan_external(section: &Value, request: &External) -> Result<ExternalChange, String> {
    let previous_external = section.get("external").is_some_and(js::truthy);
    let previous_provider = if text(section, "external_provider") == "openai" { "openai" } else { "ollama" };
    let provider = if request.provider == "openai" { "openai" } else { "ollama" };
    let stored_url = section.get(provider_key(provider)).map(|config| text(config, "url")).unwrap_or_default();
    let url = request.url.clone().unwrap_or(stored_url).trim().trim_end_matches('/').to_owned();
    if request.external && url.is_empty() { return Err("external AI server URL is required".into()); }
    if request.external && !(url.to_lowercase().starts_with("http://") || url.to_lowercase().starts_with("https://")) { return Err("external AI server URL must start with http:// or https://".into()); }
    Ok(ExternalChange { mode_changed: previous_external != request.external || (request.external && previous_external && previous_provider != provider), enabled: section.get("enabled").is_some_and(js::truthy) })
}

/// Applies the external server settings (second half): remembers the model of the mode that is left, stores the
/// URL/key, and switches to the model remembered for the new mode.
pub async fn apply_external(request: &External) -> Result<(), String> {
    let provider = if request.provider == "openai" { "openai" } else { "ollama" }.to_owned();
    change(|section| {
        let previous_external = section.get("external").is_some_and(js::truthy);
        let previous_provider = if section.get("external_provider").and_then(Value::as_str) == Some("openai") { "openai" } else { "ollama" }.to_owned();
        let active_model = text(&Value::Object(section.clone()), "model");
        let url = request.url.clone().unwrap_or_else(|| provider_config(section, &provider).get("url").map(js::to_string).unwrap_or_default()).trim().trim_end_matches('/').to_owned();
        if previous_external { provider_config(section, &previous_provider).insert("model".into(), json!(active_model)); } else { section.insert("internal_model".into(), json!(active_model)); }
        let target = provider_config(section, &provider);
        target.insert("url".into(), json!(url));
        if request.clear_api_key { target.insert("api_key".into(), json!("")); }
        else if let Some(key) = request.api_key.as_ref().map(|key| key.trim()).filter(|key| !key.is_empty()) { target.insert("api_key".into(), json!(key)); }
        let remembered = if request.external { target.get("model").map(js::to_string).unwrap_or_default() } else { section.get("internal_model").map(js::to_string).unwrap_or_default() };
        section.insert("external".into(), json!(request.external));
        section.insert("external_provider".into(), json!(provider));
        section.insert("model".into(), json!(remembered.trim()));
    }).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn migrated(mut section: Value) -> (Value, bool) { let changed = migrate(section.as_object_mut().unwrap()); (section, changed) }

    #[test]
    fn the_old_single_external_server_becomes_the_ollama_provider() {
        let (section, changed) = migrated(json!({"enabled": true, "external": true, "model": "llama3", "external_url": " http://box:11434 ", "api_key": "k", "external_model": "m"}));
        assert!(changed);
        assert_eq!(section["external_ollama"], json!({"url": "http://box:11434", "api_key": "k", "model": "m"}));
        assert_eq!((section.get("external_url"), section.get("api_key"), section.get("external_model")), (None, None, None));
        assert_eq!((section["external_provider"].clone(), section["internal_model"].clone(), section["external_openai"].clone()), (json!("ollama"), json!(""), json!({})));
        // Migrated documents stay as they are.
        let (_, again) = migrated(section);
        assert!(!again);
    }

    #[test]
    fn an_external_mode_without_a_provider_model_remembers_the_active_one() {
        let (section, _) = migrated(json!({"external": true, "external_provider": "openai", "model": "gpt", "external_openai": {"url": "u"}}));
        assert_eq!(section["external_openai"]["model"], "gpt");
        let (internal, _) = migrated(json!({"model": " gemma3:1b "}));
        assert_eq!(internal["internal_model"], "gemma3:1b");
    }

    #[test]
    fn the_external_request_is_validated_like_ts() {
        let section = json!({"enabled": true, "external": false, "external_provider": "ollama", "external_ollama": {"url": "http://saved"}});
        let request = |external: bool, provider: &str, url: Option<&str>| External { external, provider: provider.into(), url: url.map(str::to_owned), api_key: None, clear_api_key: false };
        assert_eq!(plan_external(&section, &request(true, "ollama", Some(" "))).err().unwrap(), "external AI server URL is required");
        assert_eq!(plan_external(&section, &request(true, "ollama", Some("ftp://x"))).err().unwrap(), "external AI server URL must start with http:// or https://");
        let change = plan_external(&section, &request(true, "ollama", None)).unwrap();
        assert!(change.mode_changed && change.enabled, "the saved URL is used when none is sent");
        assert!(!plan_external(&section, &request(false, "ollama", None)).unwrap().mode_changed);
        // A provider switch inside the external mode is a mode change too.
        let external = json!({"external": true, "external_provider": "ollama"});
        assert!(plan_external(&external, &request(true, "openai", Some("https://api"))).unwrap().mode_changed);
        assert!(!plan_external(&external, &request(true, "ollama", Some("https://api"))).unwrap().mode_changed);
    }
}
