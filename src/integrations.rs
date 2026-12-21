//! The panel's view of `integrations.json` (TS IntegrationsHelper `getIntegrationsSafe`) without
//! any secret, plus the runtime connection state that is never stored on disk.
//! The view also fills in the neopixel/ollama defaults; the neopixel one is written back by
//! `ensure_default_neopixel` when the strips are read, the ollama one by the ollama module.
use crate::{config::integrations, internal::log, macros::js, server::registry};
use serde_json::{json, Map, Value};
use std::{collections::BTreeMap, sync::Mutex};

#[derive(Default)]
struct Runtime { obs_connected: BTreeMap<String, bool>, yolobox_connected: bool, postgres: Option<(bool, String, i32)> }

static RUNTIME: Mutex<Runtime> = Mutex::new(Runtime { obs_connected: BTreeMap::new(), yolobox_connected: false, postgres: None });

fn runtime() -> std::sync::MutexGuard<'static, Runtime> { RUNTIME.lock().unwrap_or_else(|e| e.into_inner()) }

/// TS `normalizeObsName`.
pub fn obs_name(name: &str) -> String {
    let name = name.trim();
    if name.is_empty() { "default".to_owned() } else { name.to_owned() }
}

fn text(value: &Value, key: &str) -> String { value.get(key).filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default() }
fn flag(value: &Value, key: &str) -> bool { value.get(key).is_some_and(js::truthy) }
fn first<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> { keys.iter().find_map(|key| value.get(*key).filter(|v| !v.is_null())) }

fn twitch_user(token: &Value) -> Value {
    if !token.get("accessToken").is_some_and(js::truthy) { return Value::Null; }
    let user_id = first(token, &["userId", "user_id"]).map(js::to_string).unwrap_or_default();
    let login = text(token, "login");
    if user_id.is_empty() && login.is_empty() { return Value::Null; }
    json!({"user_id": user_id, "login": login, "display_name": login, "profile_image_url": ""})
}

/// Builds the safe view from the stored document and the runtime state.
fn safe_view(document: &Value) -> Value {
    let section = |name: &str| document.get(name).cloned().unwrap_or(Value::Null);
    let (twitch, postgres, ollama, cloud) = (section("twitch"), section("postgres"), section("ollama"), section("cloud"));
    let runtime = runtime();

    let mut obs = Map::new();
    if let Some(stored) = document.get("obs").and_then(Value::as_object) {
        for (raw, connection) in stored {
            let name = obs_name(raw);
            let connected = runtime.obs_connected.get(&name).copied().unwrap_or(false);
            obs.insert(name, json!({"ip": connection.get("ip").cloned().unwrap_or(Value::Null), "port": connection.get("port").cloned().unwrap_or(Value::Null),
                "hasPassword": flag(connection, "password"), "connected": connected}));
        }
    }
    let mut neopixel = section("neopixel").as_object().cloned().unwrap_or_default();
    neopixel.entry("tablet_leds").or_insert(json!({"gpio": 17, "amount": 2, "heartbeat_index": 1}));

    let provider = if text(&ollama, "external_provider") == "openai" { "openai" } else { "ollama" };
    let active = ollama.get(if provider == "openai" { "external_openai" } else { "external_ollama" }).cloned().unwrap_or(Value::Null);
    let external = |name: &str| {
        let config = ollama.get(name).cloned().unwrap_or(Value::Null);
        json!({"url": text(&config, "url"), "model": text(&config, "model"), "has_api_key": flag(&config, "api_key")})
    };
    // `internal_model` falls back to the active model when it was never stored (TS migration).
    let internal_model = if ollama.get("internal_model").is_some() { text(&ollama, "internal_model") }
        else if flag(&ollama, "external") { String::new() } else { text(&ollama, "model").trim().to_owned() };

    json!({
        "twitch": {
            "client_id": first(&twitch, &["client_id", "clientId"]).map(js::to_string).unwrap_or_default(),
            "hasClientSecret": first(&twitch, &["client_secret", "clientSecret"]).is_some_and(js::truthy),
            "control": twitch.get("control").is_some_and(|t| flag(t, "accessToken")),
            "message": twitch.get("message").is_some_and(|t| flag(t, "accessToken")),
            "control_user": twitch_user(&twitch["control"]),
            "message_user": twitch_user(&twitch["message"]),
        },
        "postgres": {
            "host": postgres.get("host").map_or("/var/run/postgresql".to_owned(), js::to_string),
            "port": js::number(postgres.get("port").and_then(Value::as_f64).unwrap_or(5432.0)),
            "database": postgres.get("database").map_or("streambot".to_owned(), js::to_string),
            "user": text(&postgres, "user"),
            "connected": runtime.postgres.as_ref().is_some_and(|status| status.0),
            "error": runtime.postgres.as_ref().map_or("", |status| status.1.as_str()),
            "schema_version": runtime.postgres.as_ref().map_or(0, |status| status.2),
        },
        "wled": document.get("wled").cloned().unwrap_or_else(|| json!({})),
        "obs": obs,
        "yolobox": {"enabled": document.get("yolobox").is_some_and(|y| flag(y, "enabled")), "connected": runtime.yolobox_connected},
        "neopixel": neopixel,
        "steam": {"has_api_key": document.get("steam").is_some_and(|s| flag(s, "api_key"))},
        "cloud": {
            "enabled": flag(&cloud, "enabled"), "registered": flag(&cloud, "instance_token"),
            "instance_id": text(&cloud, "instance_id"), "streamer_id": text(&cloud, "streamer_id"),
            "name": text(&cloud, "name"), "websocket_url": text(&cloud, "websocket_url"),
        },
        "ollama": {
            "enabled": flag(&ollama, "enabled"), "model": text(&ollama, "model"), "internal_model": internal_model,
            "context_size": js::number(ollama.get("context_size").map(js::to_number).filter(|n| n.is_finite()).unwrap_or(0.0)),
            "external": flag(&ollama, "external"), "external_provider": provider,
            "external_url": text(&active, "url"), "has_api_key": flag(&active, "api_key"),
            "external_ollama": external("external_ollama"), "external_openai": external("external_openai"),
        },
    })
}

pub async fn safe() -> Value { safe_view(&integrations::read().await.unwrap_or_else(|_| json!({}))) }

/// `notify_integrations_update` (TS `emitIntegrationsUpdate`).
pub async fn emit_update() { registry::notify("notify_integrations_update", safe().await); }

pub async fn set_obs_connected(name: &str, connected: bool) {
    let name = obs_name(name);
    if !integrations::section("obs").await.get(&name).is_some_and(|c| !c.is_null()) { return; }
    {
        let mut runtime = runtime();
        if runtime.obs_connected.get(&name) == Some(&connected) { return; }
        runtime.obs_connected.insert(name, connected);
    }
    emit_update().await;
}

pub fn yolobox_connected() -> bool { runtime().yolobox_connected }

/// TS `setYoloboxIntegrationEnabled`: only the flag is stored; connecting is the caller's business.
pub async fn set_yolobox_enabled(enabled: bool) -> anyhow::Result<()> {
    integrations::update(|document| {
        let section = document.entry("yolobox").or_insert_with(|| json!({}));
        if !section.is_object() { *section = json!({}); }
        section["enabled"] = json!(enabled);
        true
    }).await?;
    if !enabled { runtime().yolobox_connected = false; }
    emit_update().await;
    Ok(())
}

/// TS `setYoloboxIntegrationConnected`: the panels hear about changes only.
pub async fn set_yolobox_connected(connected: bool) {
    {
        let mut runtime = runtime();
        if runtime.yolobox_connected == connected { return; }
        runtime.yolobox_connected = connected;
    }
    emit_update().await;
}

/// TS `setPostgresRuntimeStatus`; a failed connect keeps the version it had.
pub async fn set_postgres_status(connected: bool, error: &str, schema_version: i32) {
    {
        let mut runtime = runtime();
        let version = if connected { schema_version } else { runtime.postgres.as_ref().map_or(0, |status| status.2) };
        runtime.postgres = Some((connected, error.to_owned(), version));
    }
    emit_update().await;
}

/// The stored Postgres settings (TS `getPostgresIntegration` without the defaults).
/// TS `getCloudIntegration`.
pub async fn cloud() -> Value { integrations::section("cloud").await }

/// TS `setCloudIntegrationEnabled`.
pub async fn set_cloud_enabled(enabled: bool) -> anyhow::Result<()> {
    integrations::update(|doc| {
        let cloud = doc.entry("cloud").or_insert_with(|| json!({}));
        if !cloud.is_object() { *cloud = json!({}); }
        cloud["enabled"] = Value::Bool(enabled);
        true
    }).await?;
    emit_update().await;
    Ok(())
}

/// TS `setCloudIntegrationRegistration`: merges `data` into the section; `enabled` defaults to true.
pub async fn set_cloud_registration(data: Map<String, Value>) -> anyhow::Result<()> {
    integrations::update(|doc| {
        let mut cloud = doc.get("cloud").and_then(Value::as_object).cloned().unwrap_or_default();
        let enabled = data.get("enabled").filter(|v| !v.is_null()).cloned().unwrap_or(Value::Bool(true));
        cloud.extend(data);
        cloud.insert("enabled".into(), enabled);
        doc.insert("cloud".into(), Value::Object(cloud));
        true
    }).await?;
    emit_update().await;
    Ok(())
}

/// TS `clearCloudIntegrationRegistration`.
pub async fn clear_cloud_registration() -> anyhow::Result<()> {
    integrations::update(|doc| { doc.insert("cloud".into(), json!({"enabled": false})); true }).await?;
    emit_update().await;
    Ok(())
}

pub async fn postgres() -> Value { integrations::section("postgres").await }

pub async fn clear_obs_connections() {
    let changed = {
        let mut runtime = runtime();
        let mut changed = false;
        for connected in runtime.obs_connected.values_mut() { if *connected { *connected = false; changed = true; } }
        changed
    };
    if changed { emit_update().await; }
}

/// Stored OBS connections, `{name: {ip, port?, password?}}` (TS `getObsIntegrations`).
pub async fn obs() -> Map<String, Value> { integrations::section("obs").await.as_object().cloned().unwrap_or_default() }

pub async fn add_obs(name: &str, ip: &str, port: f64, password: &str) -> anyhow::Result<()> {
    let name = obs_name(name);
    anyhow::ensure!(!ip.is_empty(), "ip is required");
    anyhow::ensure!(port.is_finite() && port > 0.0, "port is invalid");
    let host = sanitize_host(ip);
    runtime().obs_connected.insert(name.clone(), false);
    integrations::update(|document| {
        let section = document.entry("obs").or_insert_with(|| json!({}));
        if !section.is_object() { *section = json!({}); }
        section[&name] = json!({"ip": host, "port": js::number(port), "password": password});
        true
    }).await?;
    emit_update().await;
    Ok(())
}

/// TS `sanitizeHost`: no scheme, no trailing slashes.
pub fn sanitize_host(value: &str) -> String {
    let value = value.trim();
    let value = value.strip_prefix("wss://").or_else(|| value.strip_prefix("ws://")).unwrap_or(value);
    let value = value.strip_prefix("https://").or_else(|| value.strip_prefix("http://")).unwrap_or(value);
    value.trim_end_matches('/').to_owned()
}

/// TS `addWledIntegration`.
pub async fn add_wled(name: &str, ip: &str) -> anyhow::Result<()> {
    anyhow::ensure!(!name.is_empty(), "name is required");
    anyhow::ensure!(!ip.is_empty(), "ip is required");
    let host = sanitize_host(ip);
    integrations::update(|document| {
        let section = document.entry("wled").or_insert_with(|| json!({}));
        if !section.is_object() { *section = json!({}); }
        section[name] = json!({"ip": host});
        true
    }).await?;
    emit_update().await;
    Ok(())
}

/// TS `removeWledIntegration`.
pub async fn remove_wled(name: &str) -> anyhow::Result<()> {
    anyhow::ensure!(!name.is_empty(), "name is required");
    integrations::update(|document| document.get_mut("wled").and_then(Value::as_object_mut).is_some_and(|section| section.shift_remove(name).is_some())).await?;
    emit_update().await;
    Ok(())
}

const DEFAULT_NEOPIXEL: &str = "tablet_leds";

/// TS `getNeopixelIntegrations` / `ensureDefaultNeopixelIntegration`: the strips, with the default
/// `tablet_leds` (17 / 2 / heartbeat 1) written to the file when it is missing.
pub async fn ensure_default_neopixel() -> Map<String, Value> {
    let result = integrations::update(|document| {
        let section = document.entry("neopixel").or_insert_with(|| json!({}));
        if !section.is_object() { *section = json!({}); }
        if section.get(DEFAULT_NEOPIXEL).is_some_and(|strip| js::truthy(strip)) { return false; }
        section[DEFAULT_NEOPIXEL] = json!({"gpio": 17, "amount": 2, "heartbeat_index": 1});
        true
    }).await;
    match result {
        Ok(document) => document.get("neopixel").and_then(Value::as_object).cloned().unwrap_or_default(),
        Err(error) => { log::warn(&format!("neopixel integrations are not readable: {error:#}")); Map::new() }
    }
}

/// TS `addNeopixelIntegration` with `normalizeNeopixelIntegration`.
pub async fn add_neopixel(name: &str, gpio: f64, amount: f64, heartbeat_index: Option<f64>) -> anyhow::Result<()> {
    let integer = |value: f64| value.is_finite() && value.fract() == 0.0;
    anyhow::ensure!(!name.is_empty(), "name is required");
    anyhow::ensure!(integer(gpio) && gpio >= 0.0, "gpio is invalid");
    anyhow::ensure!(integer(amount) && amount > 0.0 && amount <= crate::led::neopixel::MAX_PIXELS as f64, "amount is invalid");
    let mut strip = json!({"gpio": js::number(gpio), "amount": js::number(amount)});
    if let Some(beat) = heartbeat_index {
        anyhow::ensure!(integer(beat) && beat >= 0.0 && beat < amount, "heartbeat_index is invalid");
        strip["heartbeat_index"] = js::number(beat);
    }
    integrations::update(|document| {
        let section = document.entry("neopixel").or_insert_with(|| json!({}));
        if !section.is_object() { *section = json!({}); }
        if let Some(device) = section.get(name).and_then(|current| current.get("spi_device")) {
            strip["spi_device"] = device.clone();
        }
        section[name] = strip;
        true
    }).await?;
    emit_update().await;
    Ok(())
}

/// TS `removeNeopixelIntegration`.
pub async fn remove_neopixel(name: &str) -> anyhow::Result<()> {
    anyhow::ensure!(!name.is_empty(), "name is required");
    integrations::update(|document| { document.get_mut("neopixel").and_then(Value::as_object_mut).map(|section| section.shift_remove(name)); true }).await?;
    emit_update().await;
    Ok(())
}

pub async fn remove_obs(name: &str) -> anyhow::Result<()> {
    let name = obs_name(name);
    runtime().obs_connected.remove(&name);
    integrations::update(|document| document.get_mut("obs").and_then(Value::as_object_mut).is_some_and(|section| section.remove(&name).is_some())).await?;
    emit_update().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_view_hides_secrets() {
        let view = safe_view(&json!({
            "twitch": {"clientId": "abc", "client_secret": "s3cret", "control": {"accessToken": "t", "userId": 5, "login": "me"}},
            "obs": {"main": {"ip": "10.0.0.2", "port": 4455, "password": "pw"}, " ": {"ip": "x"}},
            "ollama": {"model": " m ", "external_provider": "openai", "external_openai": {"url": "u", "api_key": "k"}},
            "cloud": {"enabled": true, "instance_token": "tok"},
        }));
        assert!(!view.to_string().contains("s3cret") && !view.to_string().contains("\"pw\"") && !view.to_string().contains("\"k\""));
        assert_eq!(view["twitch"], json!({"client_id": "abc", "hasClientSecret": true, "control": true, "message": false,
            "control_user": {"user_id": "5", "login": "me", "display_name": "me", "profile_image_url": ""}, "message_user": null}));
        assert_eq!(view["obs"]["main"], json!({"ip": "10.0.0.2", "port": 4455, "hasPassword": true, "connected": false}));
        assert_eq!(view["obs"]["default"]["hasPassword"], false);
        assert_eq!((&view["ollama"]["internal_model"], &view["ollama"]["external_url"], &view["ollama"]["has_api_key"]), (&json!("m"), &json!("u"), &json!(true)));
        assert_eq!(view["cloud"]["registered"], true);
        assert_eq!(view["neopixel"]["tablet_leds"]["gpio"], 17);
        assert_eq!(safe_view(&json!({}))["postgres"], json!({"host": "/var/run/postgresql", "port": 5432, "database": "streambot", "user": "", "connected": false, "error": "", "schema_version": 0}));
    }
}
