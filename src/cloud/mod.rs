//! Cloud integration (TS clients/cloud/CloudClient + CloudWorker): the registration with a PIN,
//! the websocket to the cloud, the state it mirrors (snapshot + deltas) and the API actions it
//! may request. The socket and state mirror run on a dedicated Tokio pool.
mod policy;
pub mod shared;

use crate::{abstracts::api::FnApi, connection, integrations, internal::{log, runtime}, macros::{self, js}, server::{apis, registry}};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Map, Value};
use shared::{create_delta, first_string, is_suppressed_update, normalize_method, normalize_params, strip_suppressed};
use std::{collections::HashMap, future::Future, io, sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock}, time::{Duration, Instant}};
use tokio::{runtime::{Handle, Runtime}, sync::{mpsc, Notify}, task::{AbortHandle, JoinHandle, JoinSet}};
use tokio_tungstenite::{connect_async, tungstenite::Message};

const RECONNECT_DELAY: Duration = Duration::from_secs(5);
const MAX_RECONNECT_FAILURES: u32 = 5;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HEARTBEAT_WATCHDOG_INTERVAL: Duration = Duration::from_secs(10);
const HEARTBEAT_STALE_AFTER: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const DASHBOARD_VERSION: i64 = 2;
const STARTUP_METHOD: &str = "notify_startup_update";

const FORWARDED_METHODS: &[&str] = &[
    "notify_music_update", "notify_playlist_update", "notify_giveaway_update", "notify_interaction", "notify_interaction_queue", "notify_auto_macros_update",
    "notify_macro_update", "notify_channel_point_update", "notify_rotating_scene_update", "notify_rotating_scene_runtime_update", "notify_audio_update",
    "notify_audio_outputs_update", "notify_audio_presets_update", "notify_obs_scene_update", "notify_obs_scene_update_named", "notify_obs_audio_update",
    "notify_obs_audio_update_named", "notify_yolobox_update", "notify_connection_update", "notify_song_request_update", "notify_twitch_user_list", "notify_microphones_update",
    STARTUP_METHOD,
];
const OBS_METHODS: &[&str] = &["notify_obs_scene_update", "notify_obs_scene_update_named", "notify_obs_audio_update", "notify_obs_audio_update_named"];

struct Pending { pairing_id: String, status: String, expires_at: Option<i64>, }

#[derive(Default)]
struct State {
    pending: Option<Pending>,
    shutting_down: bool,
    verify_in_flight: bool,
    failures: u32,
    /// Bumped per connection attempt; a socket of an older generation is ignored.
    generation: u64,
    task: Option<AbortHandle>,
    reconnect: Option<AbortHandle>,
    /// Outgoing messages of the open socket.
    out: Option<mpsc::UnboundedSender<Value>>,
    open: bool,
    /// Newest cloud-shaped state per method, kept while no socket is open as well.
    last_state: HashMap<String, Value>,
    /// What the cloud has for this socket (the baseline of the deltas).
    last_sent: HashMap<String, Value>,
    /// Moderators that have the cloud panel open.
    moderators: Vec<Value>,
    /// Moderators locked out of the cloud panel until this process restarts.
    kicked: Vec<Value>,
}

fn is_listed(list: &[Value], id: &str) -> bool { list.iter().any(|moderator| moderator["id"] == id) }

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));
static TRANSPORT: OnceLock<Handle> = OnceLock::new();
static TRANSITION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn spawn_transport<F>(work: F) -> JoinHandle<F::Output>
where F: Future + Send + 'static, F::Output: Send + 'static {
    #[cfg(test)]
    if TRANSPORT.get().is_none() { return tokio::spawn(work); }
    TRANSPORT.get().expect("cloud runtime initialized before serving requests").spawn(work)
}

fn state() -> MutexGuard<'static, State> { STATE.lock().unwrap_or_else(|e| e.into_inner()) }

fn now_ms() -> i64 { chrono::Utc::now().timestamp_millis() }

// --- configuration -------------------------------------------------------------------------

fn env(name: &str) -> String { std::env::var(name).unwrap_or_default().trim().to_owned() }

struct Urls { start: String, verify: String, websocket: String }

/// TS `getConfig`: the environment wins over the `[cloud]` section, then the defaults.
fn urls() -> Urls {
    let config = crate::config::try_get();
    let section = config.and_then(|config| config.section("cloud"));
    let setting = |key: &str| section.and_then(|section| section.get(key)).cloned().unwrap_or_default();
    let pick = |values: &[String]| values.iter().map(|value| value.trim()).find(|value| !value.is_empty()).unwrap_or_default().to_owned();
    let default = config.map(|config| config.cloud.url.clone()).unwrap_or_default();
    let base = pick(&[env("STREAMBOT_CLOUD_URL"), setting("url"), setting("base_url"), default]);
    let base = base.trim_end_matches('/').to_owned();
    let websocket = pick(&[env("STREAMBOT_CLOUD_WEBSOCKET_URL"), setting("websocket_url")]);
    let websocket = if websocket.is_empty() {
        let swapped = if let Some(rest) = base.strip_prefix("https://") { format!("wss://{rest}") } else if let Some(rest) = base.strip_prefix("http://") { format!("ws://{rest}") } else { base.clone() };
        let (scheme, rest) = swapped.split_once("://").unwrap_or(("wss", swapped.as_str()));
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        format!("{scheme}://{authority}/ws/streambot")
    } else { websocket };
    Urls {
        start: pick(&[env("STREAMBOT_CLOUD_REGISTRATION_START_URL"), setting("registration_start_url"), format!("{base}/api/v1/streambot/registration/start")]),
        verify: pick(&[env("STREAMBOT_CLOUD_REGISTRATION_VERIFY_URL"), setting("registration_verify_url"), format!("{base}/api/v1/streambot/registration/verify")]),
        websocket,
    }
}

pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname").ok().map(|name| name.trim().to_owned()).filter(|name| !name.is_empty()).unwrap_or_else(|| "streambot".into())
}

// --- state for the panel ---------------------------------------------------------------------

/// TS `getState`.
pub async fn get_state() -> Value {
    let mut result = integrations::safe().await["cloud"].as_object().cloned().unwrap_or_default();
    let connection = connection::all()["cloud"].clone();
    let (pending, pairing_id, status, expires) = {
        let state = state();
        match &state.pending {
            Some(pending) => (true, pending.pairing_id.clone(), pending.status.clone(), pending.expires_at.map_or(Value::Null, |at| json!(at))),
            None => (false, String::new(), String::new(), Value::Null),
        }
    };
    result.insert("connection".into(), connection);
    result.insert("pending_registration".into(), json!(pending));
    result.insert("pairing_id".into(), json!(pairing_id));
    result.insert("pin_required".into(), json!(pending));
    result.insert("registration_status".into(), json!(status));
    result.insert("expires_at".into(), expires);
    Value::Object(result)
}

// --- registration ------------------------------------------------------------------------------

/// The `data` of a cloud response (TS `unwrap`).
fn unwrap(body: Value) -> Value {
    match body.get("data").filter(|data| !data.is_null()) {
        Some(data) => data.clone(),
        None if body.is_null() => json!({}),
        None => body,
    }
}

async fn post_json(url: &str, body: Value) -> anyhow::Result<(u16, Value)> {
    let response = reqwest::Client::new().post(url).json(&body).timeout(Duration::from_secs(10)).send().await?;
    let status = response.status().as_u16();
    let text = response.text().await.unwrap_or_default();
    Ok((status, serde_json::from_str(&text).unwrap_or(Value::Null)))
}

fn failure_message(root: &Value, fallback: String) -> String {
    let message = first_string([root.get("message"), root.get("error")]);
    if message.is_empty() { fallback } else { message }
}

/// TS `startRegistration`.
pub async fn start_registration(name: &str) -> anyhow::Result<Value> {
    let instance_name = if name.trim().is_empty() { hostname() } else { name.trim().to_owned() };
    let twitch = crate::config::integrations::section("twitch").await;
    let login = first_string([twitch["control"].get("login"), twitch["control"].get("user_login")]);
    if login.is_empty() { anyhow::bail!("cloud registration requires a configured Twitch control login"); }

    let (status, body) = post_json(&urls().start, json!({"name": instance_name, "twitch_login": login})).await?;
    let root = unwrap(body);
    if !(200..300).contains(&status) { anyhow::bail!(failure_message(&root, format!("cloud registration start failed ({status})"))); }
    let pairing_id = first_string(["pairing_id", "pairingId", "registration_id", "registrationId", "id"].map(|key| root.get(key)));
    if pairing_id.is_empty() { anyhow::bail!("cloud registration start response is missing pairing_id"); }

    let expires_in = root.get("expires_in").or_else(|| root.get("expiresIn")).map_or(600.0, js::to_number);
    let expires_at = (expires_in.is_finite() && expires_in > 0.0).then(|| now_ms() + (expires_in * 1000.0) as i64);
    state().pending = Some(Pending { pairing_id: pairing_id.clone(), status: "pin_required".into(), expires_at });
    connection::set("cloud", json!({"enabled": true, "connected": false, "state": "auth_required", "message": "Cloud PIN verification required"}));
    log::regular(&format!("cloud registration started: pairing_id={pairing_id}"));
    Ok(json!({"status": "pin_required", "pairing_id": pairing_id, "pin_required": true, "expires_in": if expires_in.is_finite() { json!(expires_in) } else { json!(600) }}))
}

/// TS `verifyRegistration`.
pub async fn verify_registration(pin: &str) -> anyhow::Result<Value> {
    let pairing_id = {
        let mut state = state();
        if state.verify_in_flight {
            return Ok(json!({"status": "verifying", "pairing_id": state.pending.as_ref().map(|p| p.pairing_id.clone()).unwrap_or_default(), "pin_required": true}));
        }
        let now = now_ms();
        let Some(pending) = state.pending.as_mut() else { anyhow::bail!("no cloud registration is pending") };
        let pin = pin.trim();
        if pin.len() != 6 || !pin.bytes().all(|byte| byte.is_ascii_digit()) { anyhow::bail!("cloud registration PIN must contain exactly 6 digits"); }
        if pending.expires_at.is_some_and(|at| now >= at) {
            pending.status = "expired".into();
            anyhow::bail!("cloud registration PIN has expired");
        }
        pending.status = "verifying".into();
        let pairing_id = pending.pairing_id.clone();
        state.verify_in_flight = true;
        pairing_id
    };

    let result = verify_request(&pairing_id, pin.trim()).await;
    state().verify_in_flight = false;
    result
}

async fn verify_request(pairing_id: &str, pin: &str) -> anyhow::Result<Value> {
    let set_status = |status: &str| { if let Some(pending) = state().pending.as_mut() { pending.status = status.to_owned(); } };
    let (status, body) = match post_json(&urls().verify, json!({"pairing_id": pairing_id, "pin": pin})).await {
        Ok(response) => response,
        Err(error) => { set_status("pin_required"); return Err(error); }
    };
    let root = unwrap(body);
    if !(200..300).contains(&status) {
        set_status(if status == 410 { "expired" } else { "pin_required" });
        anyhow::bail!(failure_message(&root, format!("cloud registration verification failed ({status})")));
    }

    let instance = root.get("instance").filter(|v| !v.is_null()).or_else(|| root.get("streambot").filter(|v| !v.is_null())).unwrap_or(&root);
    let token = first_string(["instance_token", "instanceToken", "token", "access_token"].map(|key| root.get(key)).into_iter().chain(["instance_token", "instanceToken", "token"].map(|key| instance.get(key))));
    if token.is_empty() {
        set_status("pin_required");
        anyhow::bail!("cloud registration verification response is missing instance token");
    }

    let mut data = Map::new();
    data.insert("enabled".into(), json!(true));
    data.insert("instance_id".into(), json!(first_string([root.get("instance_id"), root.get("instanceId"), instance.get("id"), instance.get("instance_id")])));
    data.insert("instance_token".into(), json!(token));
    data.insert("streamer_id".into(), json!(first_string([root.get("streamer_id"), root.get("streamerId"), root["streamer"].get("id"), instance.get("streamer_id")])));
    let name = first_string([instance.get("name"), root.get("name")]);
    data.insert("name".into(), json!(if name.is_empty() { hostname() } else { name }));
    data.insert("websocket_url".into(), json!(first_string([root.get("websocket_url"), root.get("websocketUrl"), instance.get("websocket_url")])));
    integrations::set_cloud_registration(data).await?;

    state().pending = None;
    connect(true).await?;
    log::success("cloud registration PIN verified");
    Ok(json!({"status": "connected", "pin_required": false, "cloud": integrations::safe().await["cloud"].clone()}))
}

/// TS `setEnabled`.
pub async fn set_enabled(enabled: bool) -> anyhow::Result<Value> {
    let _transition = TRANSITION.lock().await;
    integrations::set_cloud_enabled(enabled).await?;
    if enabled { connect_locked(true).await?; } else { disconnect_locked().await; }
    Ok(get_state().await)
}

/// TS `removeRegistration`.
pub async fn remove_registration() -> anyhow::Result<Value> {
    let _transition = TRANSITION.lock().await;
    {
        let mut state = state();
        state.verify_in_flight = false;
        state.pending = None;
    }
    integrations::clear_cloud_registration().await?;
    disconnect_locked().await;
    Ok(get_state().await)
}

// --- connection ------------------------------------------------------------------------------------

/// TS `connect`.
pub async fn connect(reset_failures: bool) -> anyhow::Result<()> {
    let _transition = TRANSITION.lock().await;
    connect_locked(reset_failures).await
}

async fn connect_locked(reset_failures: bool) -> anyhow::Result<()> {
    let (generation, was_open) = {
        let mut state = state();
        if state.shutting_down { return Ok(()); }
        if reset_failures { state.failures = 0; }
        let was_open = state.open;
        stop_transport(&mut state);
        (state.generation, was_open)
    };
    if was_open {
        crate::webcam::stream::handle_cloud_state(false);
        crate::bot2bot::set_peers(&Value::Null);
    }
    let integration = integrations::cloud().await;
    if !js::truthy(&integration["enabled"]) {
        connection::set("cloud", json!({"enabled": false, "connected": false, "state": "disconnected", "message": "Cloud integration disabled"}));
        return Ok(());
    }
    let token = js::to_string(&integration["instance_token"]);
    if token.is_empty() || integration["instance_token"].is_null() {
        connection::set("cloud", json!({"enabled": true, "connected": false, "state": "auth_required", "message": "Cloud registration required"}));
        return Ok(());
    }
    let configured = first_string([integration.get("websocket_url")]);
    let target = if configured.is_empty() { urls().websocket } else { configured };
    let mut url = url::Url::parse(&target)?;
    url.query_pairs_mut().append_pair("token", &token);
    log::regular(&format!("connect cloud integration: {}://{}{}", url.scheme(), url.host_str().unwrap_or_default(), url.path()));
    connection::set("cloud", json!({"enabled": true, "connected": false, "state": "connecting", "message": "connecting"}));

    let (out, receiver) = mpsc::unbounded_channel();
    let mut state = state();
    state.out = Some(out);
    state.task = Some(spawn_transport(run_socket(url.to_string(), generation, receiver)).abort_handle());
    Ok(())
}

fn stop_transport(state: &mut State) {
    state.generation += 1;
    state.open = false;
    state.out = None;
    if let Some(task) = state.task.take() { task.abort(); }
    if let Some(reconnect) = state.reconnect.take() { reconnect.abort(); }
}

async fn disconnect_locked() {
    {
        let mut state = state();
        state.failures = 0;
        stop_transport(&mut state);
    }
    publish_moderators(&Value::Null);
    crate::bot2bot::set_peers(&Value::Null);
    crate::webcam::stream::handle_cloud_state(false);
    let enabled = js::truthy(&integrations::cloud().await["enabled"]);
    connection::set("cloud", json!({"enabled": enabled, "connected": false, "state": "disconnected", "message": "disconnected"}));
}

/// Whether the cloud socket is open (TS `isOpen`).
pub fn is_open() -> bool { state().open }

/// A raw protocol message to the cloud, e.g. `webcam_stream_start` (TS `sendRaw`).
pub fn send_raw(payload: Value) -> bool {
    let state = state();
    state.open && state.out.as_ref().is_some_and(|out| out.send(payload).is_ok())
}

fn send(payload: Value) {
    if let Some(out) = state().out.as_ref() { let _ = out.send(payload); }
}

async fn run_socket(url: String, generation: u64, outgoing: mpsc::UnboundedReceiver<Value>) {
    let (code, reason) = socket_loop(&url, generation, outgoing).await;
    handle_close(generation, code, &reason).await;
}

async fn socket_loop(url: &str, generation: u64, mut outgoing: mpsc::UnboundedReceiver<Value>) -> (u16, String) {
    let socket = match tokio::time::timeout(CONNECT_TIMEOUT, connect_async(url)).await {
        Ok(Ok((socket, _))) => socket,
        Ok(Err(error)) => {
            log::warn(&format!("cloud integration websocket error: {error}"));
            return (1006, String::new());
        }
        Err(_) => return (1006, "cloud websocket handshake timed out".into()),
    };
    {
        let _transition = TRANSITION.lock().await;
        if state().generation != generation { return (1000, String::new()); }
        on_open();
    }

    // One writer preserves frame order. The reader and watchdog keep polling
    // when the peer is slow to accept updates from that writer.
    let (mut writer, mut reader) = socket.split();
    let flush = Arc::new(Notify::new());
    let ping = flush.clone();
    let mut workers = JoinSet::new();
    workers.spawn(async move {
        loop {
            let result = tokio::select! {
                payload = outgoing.recv() => match payload {
                    Some(payload) => tokio::time::timeout(WRITE_TIMEOUT, writer.send(Message::text(payload.to_string()))).await,
                    None => return (1000, String::new()),
                },
                _ = flush.notified() => tokio::time::timeout(WRITE_TIMEOUT, writer.flush()).await,
            };
            // Only a pending socket write is timed out. An idle queue is normal.
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => return (1006, format!("cloud websocket write failed: {error}")),
                Err(_) => return (1006, "cloud websocket write timed out".into()),
            }
        }
    });
    workers.spawn(async move {
        let mut last_activity = Instant::now();
        let mut watchdog = tokio::time::interval(HEARTBEAT_WATCHDOG_INTERVAL);
        loop {
            tokio::select! {
                message = reader.next() => match message {
                    None => return (1006, String::new()),
                    Some(Err(error)) => return (1006, format!("cloud websocket read failed: {error}")),
                    Some(Ok(message)) => {
                        last_activity = Instant::now();
                        match message {
                            Message::Text(text) => handle_message(text.as_str(), generation),
                            // Tungstenite queues the Pong when it reads a Ping.
                            Message::Ping(_) => ping.notify_one(),
                            Message::Close(frame) => return frame.map_or((1005, String::new()), |frame| (u16::from(frame.code), frame.reason.to_string())),
                            _ => {}
                        }
                    }
                },
                _ = watchdog.tick() => {
                    let idle = last_activity.elapsed();
                    if idle > HEARTBEAT_STALE_AFTER {
                        log::warn(&format!("cloud websocket heartbeat stale for {}s; reconnecting", idle.as_secs()));
                        return (1006, "heartbeat stale".into());
                    }
                },
            }
        }
    });
    let outcome = match workers.join_next().await {
        Some(Ok(outcome)) => outcome,
        Some(Err(error)) => (1006, format!("cloud websocket worker failed: {error}")),
        None => (1006, "cloud websocket workers stopped".into()),
    };
    workers.shutdown().await;
    outcome
}

fn on_open() {
    connection::set("cloud", json!({"enabled": true, "connected": true, "state": "connected", "message": "connected"}));
    log::success("cloud integration connected");
    sync_moderators();
    let dashboard = dashboard_snapshot();
    {
        let mut state = state();
        state.failures = 0;
        state.open = true;
        queue_snapshot(&mut state, dashboard);
    }
    crate::webcam::stream::handle_cloud_state(true);
}

async fn handle_close(generation: u64, code: u16, reason: &str) {
    let _transition = TRANSITION.lock().await;
    {
        let mut state = state();
        if state.generation != generation { return; }
        state.open = false;
        state.out = None;
        state.task = None;
    }
    publish_moderators(&Value::Null);
    crate::bot2bot::set_peers(&Value::Null);
    crate::webcam::stream::handle_cloud_state(false);
    let suffix = if reason.is_empty() { String::new() } else { format!(": {reason}") };
    log::warn(&format!("cloud websocket closed ({code}{suffix})"));
    let enabled = js::truthy(&integrations::cloud().await["enabled"]);
    connection::set("cloud", json!({"enabled": enabled, "connected": false, "state": "disconnected", "message": format!("disconnected ({code}{suffix})")}));

    if !enabled { return; }
    let mut state = state();
    state.failures += 1;
    let failures = state.failures;
    if failures >= MAX_RECONNECT_FAILURES {
        drop(state);
        connection::set("cloud", json!({"enabled": true, "connected": false, "state": "error", "message": format!("reconnect failed {failures}/{MAX_RECONNECT_FAILURES}; stopped")}));
        log::warn(&format!("cloud reconnect failed {failures}/{MAX_RECONNECT_FAILURES}; stopping reconnect attempts"));
        return;
    }
    log::notice(&format!("cloud reconnect {failures}/{MAX_RECONNECT_FAILURES}"));
    state.reconnect = Some(spawn_transport(reconnect_after(generation, RECONNECT_DELAY)).abort_handle());
}

fn reconnect_after(generation: u64, delay: Duration) -> futures_util::future::BoxFuture<'static, ()> {
    // Break the future type cycle between a socket closing and its next connection.
    Box::pin(async move {
        tokio::time::sleep(delay).await;
        let _transition = TRANSITION.lock().await;
        {
            let mut state = state();
            if state.generation != generation || state.shutting_down { return; }
            // Unregister this timer before reconnecting so stop_transport cannot abort it.
            state.reconnect = None;
        }
        if let Err(error) = connect_locked(false).await { log::warn(&format!("cloud reconnect failed: {error:#}")); }
    })
}

// --- state mirror -----------------------------------------------------------------------------------

/// TS `getRemoteObsState`: the one combined section the cloud keeps for OBS.
fn remote_obs_state() -> Value {
    json!({"connection_names": crate::obs::connection_names(), "connected_connections": crate::obs::connected_names(), "scenes": crate::obs::all_scene_data(), "audio": crate::obs::all_audio_data()})
}

/// TS `handleLocalUpdate`: remembers the newest state and forwards what changed.
fn handle_local_update(method: &str, data: &Value) {
    if !method.starts_with("notify_") || !FORWARDED_METHODS.contains(&method) { return; }
    if method == STARTUP_METHOD {
        let mut state = state();
        if !state.open { return; }
        let startup = crate::status();
        if state.last_sent.get(method) == Some(&startup) { return; }
        if let Some(out) = &state.out {
            let _ = out.send(json!({"type": "update", "method": method, "data": startup}));
        }
        state.last_sent.insert(method.to_owned(), startup);
        return;
    }
    let (method, data) = if OBS_METHODS.contains(&method) { ("notify_obs_update", remote_obs_state()) } else { (method, data.clone()) };
    if is_suppressed_update(method) { return; }

    let mut clean = strip_suppressed(&data);
    // The local panels see every macro; the cloud only the ones that are not hidden from it.
    if method == "notify_macro_update" {
        let mut map = clean.as_object().cloned().unwrap_or_default();
        map.insert("macros".into(), Value::Object(macros::store::cloud_macros()));
        clean = Value::Object(map);
    }

    let mut state = state();
    state.last_state.insert(method.to_owned(), clean.clone());
    if !state.open { return; }
    let delta = match state.last_sent.get(method) {
        Some(sent) => create_delta(sent, &clean),
        None => Some(clean.clone()),
    };
    let Some(delta) = delta else { return };
    if let Some(out) = state.out.as_ref() { let _ = out.send(json!({"type": "update", "method": method, "data": delta, "partial": true})); }
    state.last_sent.insert(method.to_owned(), clean);
}

/// Every update of the registry reaches the cloud mirror, also while no socket is open.
async fn forward_updates() {
    let mut updates = registry::get().subscribe();
    loop {
        match updates.recv().await {
            Ok(update) => handle_local_update(&update.method, &update.data),
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                // Missed notifies: refresh what the registry still knows, then resend the snapshot.
                for method in FORWARDED_METHODS {
                    for data in registry::get().snapshots_of(method) { handle_local_update(method, &data); }
                }
                send_snapshot();
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
        }
    }
}

fn registry_section(method: &str) -> Option<Value> { registry::get().snapshot(method) }

/// TS `getRemoteDashboardSnapshot`. A section that does not exist yet is left out.
fn dashboard_snapshot() -> Value {
    let mut dashboard = Map::new();
    dashboard.insert("version".into(), json!(DASHBOARD_VERSION));
    dashboard.insert("updated_at".into(), json!(now_ms()));
    let mut put = |key: &str, value: Option<Value>| { if let Some(value) = value { dashboard.insert(key.to_owned(), value); } };
    put("music", registry_section("notify_music_update"));
    put("song_requests", registry_section("notify_song_request_update"));
    put("giveaway", registry_section("notify_giveaway_update"));
    put("interactions", registry_section("notify_interaction_queue"));
    put("auto_macros", registry_section("notify_auto_macros_update"));
    put("macros", Some(Value::Object(macros::store::cloud_macros())));
    put("channel_points", registry_section("notify_channel_point_update"));
    put("rotating_scene", Some(crate::rotating_scene::dashboard()));
    put("yolobox", Some(crate::yolobox::dashboard()));
    put("audio", Some(json!({"data": crate::audio::data(), "outputs": crate::audio::outputs(), "presets": crate::audio::presets()})));
    // Never left out: the cloud would keep showing a microphone that is not released anymore.
    put("microphones", Some(registry_section("notify_microphones_update").unwrap_or_else(|| json!({"items": []}))));
    put("obs", Some(remote_obs_state()));
    put("connections", Some(connection::all()));
    Value::Object(dashboard)
}

/// TS `sendSnapshot`: a fresh baseline for the deltas that follow.
pub fn send_snapshot() {
    let dashboard = dashboard_snapshot();
    let mut state = state();
    if !state.open { return; }
    queue_snapshot(&mut state, dashboard);
}

fn queue_snapshot(state: &mut State, mut dashboard: Value) {
    let startup = crate::status();
    dashboard[STARTUP_METHOD] = startup.clone();
    let mut status: Map<String, Value> = state.last_state.iter().map(|(method, data)| (method.clone(), data.clone())).collect();
    status.insert("game".into(), crate::overlay::theme::game_info());
    if let Some(music) = dashboard.get("music") { status.insert("music".into(), music.clone()); }
    status.insert("connections".into(), connection::all());
    let payload = strip_suppressed(&json!({"type": "snapshot", "data": {
        "macros": dashboard["macros"], "interactions": dashboard.get("interactions"), "status": status, "dashboard": dashboard,
    }}));
    if let Some(out) = state.out.as_ref() { let _ = out.send(payload); }
    state.last_sent = state.last_state.clone();
    state.last_sent.insert(STARTUP_METHOD.into(), startup);
}

/// TS `syncModerators`: the cloud decides who may send actions.
pub fn sync_moderators() {
    let mut moderators = crate::twitch::permissions::moderators_for_cloud();
    // While booting the list is still empty; do not lock the moderators out of the cloud.
    if moderators.is_empty() && !crate::internal::state::is_ready() { return; }
    {
        let state = state();
        moderators.retain(|moderator| !is_listed(&state.kicked, &moderator.twitch_user_id));
    }
    send(json!({"type": "moderators", "moderators": moderators}));
}

/// Takes over who has the cloud panel open. Without a cloud nobody has.
fn publish_moderators(moderators: &Value) {
    let text = |moderator: &Value, key: &str| moderator[key].as_str().unwrap_or_default().to_owned();
    let list: Vec<Value> = moderators.as_array().into_iter().flatten()
        .map(|moderator| json!({"id": text(moderator, "twitch_user_id"), "login": text(moderator, "login"), "display_name": text(moderator, "display_name")}))
        .filter(|moderator| moderator["id"] != "").collect();
    let mut state = state();
    state.moderators = list;
    notify_moderators(&state);
}

/// Called with the state locked, so the panels get the changes in order.
fn notify_moderators(state: &State) {
    registry::notify("notify_cloud_moderators", json!({"moderators": state.moderators, "kicked": state.kicked}));
}

/// Locks a moderator out of the cloud panel until the next restart, or lets them back in.
/// The cloud closes the panel of everyone who is missing in the synced moderators.
fn set_kicked(id: &str, kicked: bool) -> Result<(), String> {
    {
        let mut state = state();
        if !kicked {
            state.kicked.retain(|moderator| moderator["id"] != id);
        } else if !is_listed(&state.kicked, id) {
            let Some(index) = state.moderators.iter().position(|moderator| moderator["id"] == id) else { return Err("this moderator is not connected to the cloud panel".into()) };
            let moderator = state.moderators.remove(index);
            state.kicked.push(moderator);
        }
        notify_moderators(&state);
    }
    log::notice(&format!("cloud moderator {id} {}", if kicked { "kicked until the next restart" } else { "may use the cloud panel again" }));
    sync_moderators();
    Ok(())
}

/// Why a request from the cloud is not run: kicked moderators may not do anything, the others only what
/// `policy` lists.
fn refusal(method: &str, params: &Value, requester_id: &str) -> Option<&'static str> {
    if is_listed(&state().kicked, requester_id) { return Some("you were removed from this panel"); }
    (!policy::is_allowed(method, params)).then_some("not available through the cloud")
}

// --- incoming ----------------------------------------------------------------------------------------

fn handle_message(raw: &str, generation: u64) {
    if state().generation != generation { return; }
    let Ok(message) = serde_json::from_str::<Value>(raw) else { return };
    let top_type = js::to_string(&message["type"]).trim().to_lowercase();
    match top_type.as_str() {
        "notify_kofi_event" => { runtime::spawn(handle_kofi(message)); return; }
        "webcam_stream_credentials" => { crate::webcam::stream::handle_cloud_message(&message); return; }
        "notify_cloud_moderators" => { publish_moderators(&message["moderators"]); return; }
        "bot2bot_peers" => { crate::bot2bot::set_peers(&message["peers"]); return; }
        "bot2bot_message" => { crate::bot2bot::queue_message(message); return; }
        "bot2bot_result" => { crate::bot2bot::handle_result(&message); return; }
        "snapshot_request" | "snapshot.request" => { send_snapshot(); return; }
        _ => {}
    }

    let nested = message.get("data").filter(|data| data.is_object()).cloned().unwrap_or(Value::Null);
    let pick = |keys: &[&str]| first_string(keys.iter().map(|key| message.get(*key)).chain(keys.iter().map(|key| nested.get(*key))));
    let request_id = first_string([message.get("request_id"), message.get("requestId"), nested.get("request_id"), nested.get("requestId"), message.get("id")]);
    let requested_by = message.get("requested_by").or_else(|| message.get("requestedBy")).or_else(|| nested.get("requested_by")).or_else(|| nested.get("requestedBy")).cloned().unwrap_or(Value::Null);
    let by = first_string([requested_by.get("login"), requested_by.get("display_name"), requested_by.get("twitch_user_id")]);

    let section = pick(&["section"]);
    let action = first_string([message.get("action"), message.get("command"), nested.get("action"), nested.get("command")]);
    let explicit = pick(&["method"]);
    let method = normalize_method(&section, &action, &explicit);
    if method.is_empty() { return; }
    let object = |value: Option<&Value>| value.filter(|v| v.is_object()).cloned();
    let params = object(message.get("params")).or_else(|| object(message.get("payload"))).or_else(|| object(nested.get("params"))).or_else(|| object(nested.get("payload"))).unwrap_or_else(|| json!({}));
    let params = policy::limit_params(&method, normalize_params(&method, &params));
    if let Some(reason) = refusal(&method, &params, &first_string([requested_by.get("twitch_user_id")])) {
        log::warn(&format!("cloud API request refused: {method} by {by}: {reason}"));
        send_action_result(generation, json!({"type": "action_result", "request_id": request_id, "success": false, "error": reason}));
        return;
    }

    runtime::spawn(handle_api_request(generation, request_id, method, params, by));
}

/// TS `handleApiRequest`: runs the same API a panel would call and reports the result.
async fn handle_api_request(generation: u64, request_id: String, method: String, params: Value, by: String) {
    if state().generation != generation { return; }
    let by = if by.is_empty() { String::new() } else { format!(" by {by}") };
    log::regular(&format!("cloud API request: {method}{by}"));
    let result = match apis::websocket(&method) {
        _ if method == "status" => Ok(json!({"ready": crate::internal::state::is_ready()})),
        // Not an API of the panels: TS answers it in the dashboard actions.
        _ if method == "yolobox_preview" => crate::yolobox::preview::remote(&params).await,
        None => Err(format!("unknown websocket API method: {method}")),
        Some(api) => {
            let result = api.handle(params).await;
            match result.get("error").filter(|error| js::truthy(error)) {
                Some(error) => Err(js::to_string(error)),
                None if result.is_null() => Ok(json!({"status": "okay"})),
                None => Ok(result),
            }
        }
    };
    match result {
        Ok(data) => {
            log::success(&format!("cloud API completed: {method}{by}"));
            send_action_result(generation, json!({"type": "action_result", "request_id": request_id, "success": true, "data": data}));
        }
        Err(error) => {
            log::warn(&format!("cloud API failed: {method} - {error}"));
            send_action_result(generation, json!({"type": "action_result", "request_id": request_id, "success": false, "error": error}));
        }
    }
}

fn send_action_result(generation: u64, result: Value) {
    let state = state();
    if state.generation == generation && state.open
        && let Some(out) = &state.out { let _ = out.send(result); }
}

/// TS `handleKofiEvent`.
async fn handle_kofi(message: Value) {
    let data = message.get("data").filter(|data| data.is_object()).cloned().unwrap_or_else(|| json!({}));
    let text = |keys: &[&str]| first_string(keys.iter().map(|key| data.get(*key)));
    let event_type = { let found = text(&["type"]); if found.is_empty() { "Ko-fi".to_owned() } else { found } };
    let from_name = { let found = text(&["from_name", "fromName", "name"]); if found.is_empty() { "anonymous".to_owned() } else { found } };
    let amount = text(&["amount"]);
    let currency = text(&["currency"]);
    let detail = if amount.is_empty() { String::new() } else { format!(" ({amount}{})", if currency.is_empty() { String::new() } else { format!(" {currency}") }) };
    log::regular(&format!("Ko-fi event: {event_type} from {from_name}{detail}"));

    let id = text(&["message_id", "messageId", "kofi_transaction_id", "transaction_id"]);
    let event_uuid = format!("event_kofi_{}", if id.is_empty() { now_ms().to_string() } else { id });
    let mut payload = data.as_object().cloned().unwrap_or_default();
    payload.insert("event".into(), data.clone());
    payload.insert("eventUuid".into(), json!(event_uuid));
    payload.insert("streamer_id".into(), json!(first_string([message.get("streamer_id"), message.get("streamerId")])));
    payload.insert("received_at".into(), json!(first_string([message.get("received_at"), message.get("receivedAt")])));
    let label = format!("Ko-fi: {event_type}{}", if from_name.is_empty() { String::new() } else { format!(" from {from_name}") });

    // The generic event stays for catch-all use.
    crate::twitch::events::trigger_configured_event("event_kofi", payload.clone(), Some(label.clone())).await;

    let normalized = regex::Regex::new(r"[\s_-]+").map(|re| re.replace_all(event_type.trim().to_lowercase().as_str(), " ").into_owned()).unwrap_or_default();
    let typed = match normalized.as_str() {
        "donation" => Some("event_kofi_donation"),
        "subscription" => Some("event_kofi_subscription"),
        "shop order" => Some("event_kofi_shop_order"),
        "commission" => Some("event_kofi_commission"),
        _ => None,
    };
    if let Some(typed) = typed { crate::twitch::events::trigger_configured_event(typed, payload, Some(label)).await; }
}

// --- startup + APIs ----------------------------------------------------------------------------------

pub struct CloudService { transport: Option<Runtime> }

impl CloudService {
    pub async fn shutdown(mut self) -> io::Result<()> {
        {
            let _transition = TRANSITION.lock().await;
            state().shutting_down = true;
            disconnect_locked().await;
        }
        if let Some(transport) = self.transport.take() {
            tokio::task::spawn_blocking(move || transport.shutdown_timeout(Duration::from_secs(5)))
                .await.map_err(io::Error::other)?;
        }
        Ok(())
    }
}

impl Drop for CloudService {
    fn drop(&mut self) {
        if let Some(transport) = self.transport.take() { transport.shutdown_background(); }
    }
}

/// Starts the state mirror; the moderator cache syncs the cloud whenever it changes.
pub fn init() -> io::Result<CloudService> {
    let transport = runtime::network_pool("cloud")?;
    let handle = transport.handle().clone();
    let service = CloudService { transport: Some(transport) };
    TRANSPORT.set(handle).map_err(|_| io::Error::other("cloud runtime already initialized"))?;
    publish_moderators(&Value::Null);
    spawn_transport(forward_updates());
    crate::twitch::permissions::set_update_notifier(Some(Box::new(sync_moderators)));
    Ok(service)
}

fn api_error(error: impl std::fmt::Display, fallback: &str) -> Value {
    let message = error.to_string();
    json!({"error": if message.is_empty() { fallback.to_owned() } else { message }})
}

pub fn register_apis() -> Result<(), String> {
    apis::register(FnApi::get("cloud/status", "cloud_status", |_| async { get_state().await }))?;
    apis::register(FnApi::post("cloud/reconnect", "cloud_reconnect", |_| async {
        match connect(true).await { Ok(()) => get_state().await, Err(error) => api_error(error, "failed to reconnect cloud integration") }
    }))?;
    apis::register(FnApi::post("cloud/registration/claim", "cloud_registration_claim", |_| async {
        // Kept only so older builds fail with a useful message instead of using the superseded claim flow.
        if state().pending.is_none() { return json!({"error": "no cloud registration is pending"}); }
        json!({"error": "cloud registration now requires PIN verification; use cloud_registration_verify"})
    }))?;
    apis::register(FnApi::post("cloud/registration/start", "cloud_registration_start", |data| async move {
        let name = [&data["name"], &data["instance_name"]].into_iter().find(|v| !v.is_null()).map(js::to_string).unwrap_or_default();
        match start_registration(&name).await { Ok(result) => result, Err(error) => api_error(error, "failed to start cloud registration") }
    }))?;
    apis::register(FnApi::post("cloud/registration/verify", "cloud_registration_verify", |data| async move {
        let pin = if data["pin"].is_null() { String::new() } else { js::to_string(&data["pin"]) };
        match verify_registration(&pin).await { Ok(result) => result, Err(error) => api_error(error, "failed to verify cloud registration PIN") }
    }))?;
    apis::register(FnApi::post("cloud/remove", "cloud_remove", |_| async {
        match remove_registration().await { Ok(result) => result, Err(error) => api_error(error, "failed to remove cloud integration") }
    }))?;
    apis::register(FnApi::post("cloud/moderators/kick", "cloud_kick_moderator", |data| async move {
        let id = if data["id"].is_null() { String::new() } else { js::to_string(&data["id"]) };
        if id.is_empty() { return json!({"error": "moderator id is required"}); }
        let kicked = data["kicked"].is_null() || js::truthy(&data["kicked"]);
        match set_kicked(&id, kicked) { Ok(()) => json!({"id": id, "kicked": kicked}), Err(error) => json!({"error": error}) }
    }))?;
    apis::register(FnApi::post("cloud/toggle", "cloud_toggle", |data| async move {
        let enabled = js::truthy(if data["enabled"].is_null() { &data["enable"] } else { &data["enabled"] });
        match set_enabled(enabled).await { Ok(result) => result, Err(error) => api_error(error, "failed to toggle cloud integration") }
    }))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cloud state is global: the tests that use it run one after the other.
    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[test]
    fn responses_are_unwrapped() {
        assert_eq!(unwrap(json!({"data": {"a": 1}})), json!({"a": 1}));
        assert_eq!(unwrap(json!({"a": 1})), json!({"a": 1}));
        assert_eq!(unwrap(Value::Null), json!({}));
    }

    #[test]
    fn urls_follow_the_base_url() {
        let urls = urls();
        assert!(urls.start.ends_with("/api/v1/streambot/registration/start") && urls.verify.ends_with("/registration/verify"));
        assert!(urls.websocket.starts_with("ws") && urls.websocket.ends_with("/ws/streambot"), "{}", urls.websocket);
    }

    /// A fake cloud: gets the snapshot after opening, asks for an action and sees the result.
    #[tokio::test]
    async fn the_socket_sends_a_snapshot_and_answers_actions() {
        let _serial = SERIAL.lock().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/ws/streambot?token=x", listener.local_addr().unwrap());
        let (out, outgoing) = mpsc::unbounded_channel();
        let generation = {
            let mut state = state();
            state.generation += 1;
            state.out = Some(out);
            state.generation
        };
        let service = CloudService { transport: Some(runtime::network_pool("cloud").unwrap()) };
        let transport = service.transport.as_ref().unwrap();
        let client = transport.spawn(async move {
            let current_thread = std::thread::current();
            let worker_name = current_thread.name().unwrap();
            let id = worker_name.strip_prefix("sbbe-cloud-").expect("cloud worker thread name");
            assert!(!id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()), "{worker_name}");
            assert!(worker_name.len() <= 15, "{worker_name}");
            socket_loop(&url, generation, outgoing).await
        });

        let mut cloud = tokio_tungstenite::accept_async(listener.accept().await.unwrap().0).await.unwrap();
        async fn next<S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin>(cloud: &mut S) -> Value {
            let Message::Text(text) = tokio::time::timeout(Duration::from_secs(5), cloud.next()).await.unwrap().unwrap().unwrap() else { panic!("not text") };
            serde_json::from_str(text.as_str()).unwrap()
        }
        let snapshot = next(&mut cloud).await;
        assert_eq!(snapshot["type"], "snapshot");
        assert_eq!(snapshot["data"]["dashboard"]["version"], DASHBOARD_VERSION);
        assert!(snapshot["data"]["status"]["connections"]["cloud"]["connected"].is_boolean());
        assert!(snapshot["data"]["dashboard"][STARTUP_METHOD]["ready"].is_boolean());
        assert!(snapshot["data"]["dashboard"][STARTUP_METHOD]["dashboard_ready"].is_boolean());
        assert!(snapshot["data"]["dashboard"][STARTUP_METHOD]["components"].is_array());
        assert!(snapshot["data"]["dashboard"].get("notify_bootup_stage").is_none());

        let ping = vec![1, 2, 3];
        cloud.send(Message::Ping(ping.clone().into())).await.unwrap();
        let pong = tokio::time::timeout(Duration::from_secs(5), cloud.next()).await.unwrap().unwrap().unwrap();
        assert_eq!(pong, Message::Pong(ping.into()));

        crate::internal::state::loading("cloud_transport_test");
        handle_local_update(STARTUP_METHOD, &Value::Null);
        let startup = next(&mut cloud).await;
        assert_eq!(startup["method"], STARTUP_METHOD);
        assert!(startup["data"]["components"].as_array().unwrap().iter()
            .any(|component| component["id"] == "cloud_transport_test" && component["state"] == "loading"));

        send_action_result(generation - 1, json!({"request_id": "stale"}));
        cloud.send(Message::text(json!({"type": "action", "request_id": "r1", "section": "nothing", "action": "no_such_method", "requested_by": {"login": "mod"}}).to_string())).await.unwrap();
        let result = next(&mut cloud).await;
        assert_eq!((result["type"].clone(), result["request_id"].clone(), result["success"].clone()), (json!("action_result"), json!("r1"), json!(false)));
        assert!(result["error"].as_str().unwrap().contains("not available through the cloud"));

        cloud.send(Message::text(json!({"type": "action", "request_id": "r2", "method": "status"}).to_string())).await.unwrap();
        let result = next(&mut cloud).await;
        assert_eq!(result["request_id"], "r2");
        assert!(result["data"]["ready"].is_boolean());
        assert_eq!(result["data"].as_object().unwrap().len(), 1);

        let moderators = json!([{"twitch_user_id": "7", "login": "mod", "display_name": "Mod", "extra": 1}, {"login": "without id"}]);
        cloud.send(Message::text(json!({"type": "notify_cloud_moderators", "moderators": moderators}).to_string())).await.unwrap();
        // Messages are handled in order: the answer to the next action shows that the list was taken over.
        cloud.send(Message::text(json!({"type": "action", "request_id": "r3", "method": "status"}).to_string())).await.unwrap();
        assert_eq!(next(&mut cloud).await["request_id"], "r3");
        assert_eq!(registry::get().snapshot("notify_cloud_moderators"), Some(json!({"moderators": [{"id": "7", "login": "mod", "display_name": "Mod"}], "kicked": []})));

        // Bot2Bot messages go to their own module, never to the API requests.
        {
            let _bot2bot = crate::bot2bot::TEST_SERIAL.lock().await;
            cloud.send(Message::text(json!({"type": "bot2bot_peers", "peers": [{"instance_id": "socket-peer", "name": "Second", "online": true}]}).to_string())).await.unwrap();
            cloud.send(Message::text(json!({"type": "bot2bot_message", "id": "b1", "kind": "macro", "payload": {"macro": "x"}, "from": {"instance_id": "socket-peer", "name": "Second"}}).to_string())).await.unwrap();
            cloud.send(Message::text(json!({"type": "bot2bot_result", "id": "b2", "error": "too many messages", "receivers": []}).to_string())).await.unwrap();
            cloud.send(Message::text(json!({"type": "action", "request_id": "after-bot2bot", "method": "status"}).to_string())).await.unwrap();
            assert_eq!(next(&mut cloud).await["request_id"], "after-bot2bot");
            let peers = registry::get().snapshot("notify_bot2bot_update").unwrap()["peers"].clone();
            assert_eq!((peers[0]["id"].clone(), peers[0]["online"].clone(), peers[0]["allow_alerts"].clone()), (json!("socket-peer"), json!(true), json!(false)));
            crate::bot2bot::set_peers(&Value::Null);
        }

        // Nobody can undo a kick or change the cloud connection through the cloud.
        cloud.send(Message::text(json!({"type": "action", "request_id": "r4", "action": "cloud_kick_moderator", "payload": {"id": "7", "kicked": false}, "requested_by": {"twitch_user_id": "8"}}).to_string())).await.unwrap();
        let result = next(&mut cloud).await;
        assert_eq!((result["success"].clone(), result["error"].clone()), (json!(false), json!("not available through the cloud")));

        assert!(set_kicked("unknown", true).is_err());
        crate::twitch::permissions::add_moderator_permission("cloud_test_chan", &json!({"userId": "7", "userName": "mod"}));
        state().open = true;
        set_kicked("7", true).unwrap();
        let synced = next(&mut cloud).await;
        assert_eq!(synced["type"], "moderators");
        assert!(!synced["moderators"].as_array().unwrap().iter().any(|moderator| moderator["twitch_user_id"] == "7"));
        assert_eq!(registry::get().snapshot("notify_cloud_moderators"), Some(json!({"moderators": [], "kicked": [{"id": "7", "login": "mod", "display_name": "Mod"}]})));
        cloud.send(Message::text(json!({"type": "action", "request_id": "r5", "method": "status", "requested_by": {"twitch_user_id": "7"}}).to_string())).await.unwrap();
        let result = next(&mut cloud).await;
        assert_eq!((result["request_id"].clone(), result["success"].clone()), (json!("r5"), json!(false)));

        // A new list from the cloud does not lift the kick, only letting them back in does.
        publish_moderators(&Value::Null);
        assert!(is_listed(&state().kicked, "7"));
        set_kicked("7", false).unwrap();
        assert_eq!(next(&mut cloud).await["type"], "moderators");
        assert_eq!(refusal("status", &Value::Null, "7"), None);
        assert!(refusal("mcp_token_create", &Value::Null, "7").is_some());
        assert_eq!(registry::get().snapshot("notify_cloud_moderators"), Some(json!({"moderators": [], "kicked": []})));

        cloud.send(Message::Close(None)).await.unwrap();
        let (code, _) = client.await.unwrap();
        assert_eq!(code, 1005);
        let mut state = state();
        state.out = None;
        state.open = false;
    }

    #[tokio::test]
    async fn a_reconnect_timer_can_replace_the_socket_without_aborting_itself() {
        use crate::config::integrations::{TEST_PATH, TEST_SERIAL};
        let _cloud = SERIAL.lock().await;
        let _integrations = TEST_SERIAL.lock().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/ws/streambot", listener.local_addr().unwrap());
        let path = std::env::temp_dir().join(format!("streambot-cloud-reconnect-{}.json", uuid::Uuid::new_v4()));
        std::fs::write(&path, json!({"cloud": {"enabled": true, "instance_token": "test", "websocket_url": url}}).to_string()).unwrap();
        struct Document(std::path::PathBuf);
        impl Drop for Document {
            fn drop(&mut self) {
                *TEST_PATH.lock().unwrap() = None;
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let _document = Document(path.clone());
        *TEST_PATH.lock().unwrap() = Some(path);

        {
            let _transition = TRANSITION.lock().await;
            let mut state = state();
            stop_transport(&mut state);
            state.reconnect = Some(spawn_transport(reconnect_after(state.generation, Duration::ZERO)).abort_handle());
        }
        let (socket, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept()).await
            .expect("reconnect timer must start a socket").unwrap();
        let mut cloud = tokio_tungstenite::accept_async(socket).await.unwrap();
        let snapshot = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Message::Text(text) = cloud.next().await.unwrap().unwrap() {
                    let value: Value = serde_json::from_str(text.as_str()).unwrap();
                    if value["type"] == "snapshot" { break value; }
                }
            }
        }).await.unwrap();
        assert_eq!(snapshot["data"]["dashboard"]["version"], DASHBOARD_VERSION);
        let _transition = TRANSITION.lock().await;
        stop_transport(&mut state());
    }

    #[test]
    fn only_changes_are_forwarded() {
        let _serial = SERIAL.blocking_lock();
        let (out, mut outgoing) = mpsc::unbounded_channel();
        {
            let mut state = state();
            state.out = Some(out);
            state.open = true;
            state.last_sent.clear();
        }
        handle_local_update("notify_giveaway_update", &json!({"active": true, "n": 1}));
        handle_local_update("notify_giveaway_update", &json!({"active": true, "n": 2}));
        handle_local_update("notify_giveaway_update", &json!({"active": true, "n": 2}));
        handle_local_update("notify_not_forwarded", &json!({"x": 1}));
        let first = outgoing.try_recv().unwrap();
        let second = outgoing.try_recv().unwrap();
        assert!(outgoing.try_recv().is_err());
        assert_eq!((first["data"].clone(), second["data"].clone(), second["partial"].clone()), (json!({"active": true, "n": 1}), json!({"n": 2}), json!(true)));
        let mut state = state();
        state.out = None;
        state.open = false;
    }
}
