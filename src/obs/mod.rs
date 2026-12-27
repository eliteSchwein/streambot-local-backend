//! OBS connections (TS `clients/obs/OBSClient.ts`): one task per configured OBS, scene and audio
//! data published to the panels, OBS events as configured macro events, reconnect after 5 s.
pub mod api;
pub mod macro_task;
pub mod protocol;
pub mod scenes;

use crate::{config, integrations, internal::{log, runtime}, macros::js, server::registry, twitch::events::trigger_configured_event};
use futures_util::future::{join_all, BoxFuture};
use protocol::{Incoming, ObsError, ObsSocket};
use serde_json::{json, Map, Value};
use std::{collections::HashMap, sync::{Arc, LazyLock, Mutex, MutexGuard}, time::Duration};
use tokio::task::AbortHandle;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const RECONNECT_DELAY: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct ObsConfig { ip: String, port: u16, password: String }

struct Connection {
    name: String,
    config: ObsConfig,
    /// Tells connections of an earlier `connect()` apart; their late events are ignored.
    generation: u64,
    connected: bool,
    socket: Option<Arc<ObsSocket>>,
    scene_data: Vec<Value>,
    audio_data: Map<String, Value>,
    event_fetching: bool,
    event_fetch_pending: bool,
    /// `(uuid, name)` of the scene a switch is going to; published as `switching: true`.
    switching: Option<(String, String)>,
    switching_timer: Option<AbortHandle>,
    transition_active: bool,
}

#[derive(Default)]
struct State { connections: Vec<Connection>, reconnects: HashMap<String, AbortHandle>, generation: u64 }

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Default::default);

fn state() -> MutexGuard<'static, State> { STATE.lock().unwrap_or_else(|e| e.into_inner()) }

impl State {
    fn connection(&mut self, name: &str) -> Option<&mut Connection> { self.connections.iter_mut().find(|c| c.name == name) }
}

fn debug_error(context: &str, error: &dyn std::fmt::Display) {
    log::debug(&format!("{context}:"));
    log::debug(&error.to_string());
}

/// TS `normalizeConnectionName`.
fn connection_name(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    let rest = if lower.starts_with("obs") { raw[3..].trim_start() } else { raw };
    let name = rest.trim();
    if name.is_empty() { "default".to_owned() } else { name.to_owned() }
}

fn parse_config(value: &Value) -> Option<ObsConfig> {
    let ip = value.get("ip").filter(|ip| js::truthy(ip))?;
    let port = value.get("port").filter(|p| !p.is_null()).map_or(4455.0, js::to_number);
    Some(ObsConfig {
        ip: js::to_string(ip).trim().to_owned(),
        port: if port.is_finite() && (0.0..=65535.0).contains(&port) { port as u16 } else { 4455 },
        password: value.get("password").filter(|p| !p.is_null()).map(js::to_string).unwrap_or_default(),
    })
}

/// Stored connections, falling back to the `[obs]` sections of the `.env` of older installs.
async fn configs() -> Vec<(String, ObsConfig)> {
    let mut found: Vec<(String, ObsConfig)> = Vec::new();
    for (raw, value) in integrations::obs().await {
        if let Some(parsed) = parse_config(&value) { found.push((connection_name(&raw), parsed)); }
    }
    if !found.is_empty() { return found; }
    let Some(config) = config::try_get() else { return found };
    let legacy = |values: &std::collections::BTreeMap<String, String>| parse_config(&json!(values));
    for (name, values) in config.sections_with_prefix("obs") {
        if let Some(parsed) = legacy(values) { found.push((connection_name(name), parsed)); }
    }
    if found.is_empty()
        && let Some(parsed) = config.section("obs").and_then(legacy) { found.push(("default".to_owned(), parsed)); }
    found
}

// ---- published state ------------------------------------------------------------------------

/// Sends the stored scene data of a connection to all clients (TS `publishSceneData`).
fn publish_scenes(state: &mut State, name: &str) {
    let is_default = name == "default";
    let Some(connection) = state.connection(name) else { return };
    let target = connection.switching.clone();
    scenes::mark_switching(&mut connection.scene_data, target.as_ref());
    let data = Value::Array(connection.scene_data.clone());
    if is_default { registry::notify("notify_obs_scene_update", data.clone()); }
    registry::notify("notify_obs_scene_update_named", json!({"connection": name, "scenes": data}));
}

fn publish_audio(connection: &Connection) {
    let audio = Value::Object(connection.audio_data.clone());
    if connection.name == "default" { registry::notify("notify_obs_audio_update", audio.clone()); }
    registry::notify("notify_obs_audio_update_named", json!({"connection": connection.name, "audio": audio}));
}

pub fn register_task() { macro_task::register_task(); }

/// The panels get empty states until OBS reports (TS `initialSend` of the default connection).
pub fn init() {
    registry::notify("notify_obs_scene_update", json!([]));
    registry::notify("notify_obs_audio_update", json!({}));
}

pub fn scene_data(name: &str) -> Vec<Value> {
    let mut state = state();
    match state.connection(name) {
        Some(connection) => connection.scene_data.clone(),
        None => { log::warn(&format!("obs connection not found: {name}")); Vec::new() }
    }
}

/// TS `getConnectionNames`.
pub fn connection_names() -> Vec<String> { state().connections.iter().map(|c| c.name.clone()).collect() }

/// TS `getAllSceneData`: `{connection: scenes}`.
pub fn all_scene_data() -> Value { Value::Object(state().connections.iter().map(|c| (c.name.clone(), Value::Array(c.scene_data.clone()))).collect()) }

/// TS `getAllAudioData`: `{connection: audio}`.
pub fn all_audio_data() -> Value { Value::Object(state().connections.iter().map(|c| (c.name.clone(), Value::Object(c.audio_data.clone()))).collect()) }

/// TS `getConnectedConnectionNames`.
pub fn connected_names() -> Vec<String> { state().connections.iter().filter(|c| c.connected && c.socket.is_some()).map(|c| c.name.clone()).collect() }

/// TS `getSceneItemByUuid`.
pub fn item_by_uuid(uuid: &str, connection: &str, canvas_uuid: Option<&str>) -> Option<Value> {
    scenes::item_by_uuid(&scene_data(connection), uuid, canvas_uuid)
}

/// The socket of a connected connection (TS `getOBSWebSocket`).
pub fn socket(name: &str) -> Option<Arc<ObsSocket>> {
    let mut state = state();
    let connection = state.connection(name);
    if connection.is_none() { log::warn(&format!("obs connection not found: {name}")); }
    connection.and_then(|c| c.socket.clone())
}

// ---- events as macros -----------------------------------------------------------------------

/// TS `emitObsEvent`: triggers the macro configured for `event_obs_*`.
async fn emit_event(config_name: &str, name: &str, data: Value) {
    let (connected, config) = {
        let mut state = state();
        match state.connection(name) { Some(c) => (c.connected, c.config.clone()), None => return }
    };
    let mut event = Map::new();
    event.insert("connectionName".into(), json!(name));
    event.insert("connected".into(), json!(connected));
    if let Value::Object(extra) = data { event.extend(extra); }
    let mut variables = event.clone();
    variables.insert("event".into(), Value::Object(event));
    variables.insert("obsConnection".into(), json!({"name": name, "connected": connected, "ip": config.ip, "port": config.port}));
    let label = format!("OBS {name}: {}", config_name.trim_start_matches("event_obs_").replace('_', " "));
    trigger_configured_event(config_name, variables, Some(label)).await;
}

fn emit_in_background(config_name: &'static str, name: &str, data: Value) {
    let name = name.to_owned();
    runtime::spawn(async move { emit_event(config_name, &name, data).await });
}

// ---- connect / disconnect -------------------------------------------------------------------

/// (Re)connects every configured OBS (TS `connect`).
pub async fn connect() {
    let configs = configs().await;
    disconnect().await;
    state().connections.clear();
    integrations::clear_obs_connections().await;
    if configs.is_empty() {
        log::debug("OBS Config not found, disable OBS Client");
        publish_defaults();
        return;
    }
    for (name, config) in configs { connect_single(name, config).await; }
    update_source_filters_safe();
}

fn publish_defaults() {
    registry::notify("notify_obs_scene_update", json!([]));
    registry::notify("notify_obs_audio_update", json!({}));
}

/// TS `updateSourceFiltersSafe`: applies the category's source filters, errors are only logged.
fn update_source_filters_safe() { runtime::spawn(crate::sources::update()); }

async fn disconnect() {
    let (sockets, names) = {
        let mut state = state();
        for timer in state.reconnects.drain().map(|(_, timer)| timer) { timer.abort(); }
        state.generation += 1;
        let mut sockets = Vec::new();
        let mut names = Vec::new();
        for connection in state.connections.iter_mut() {
            let was_connected = connection.connected;
            connection.connected = false;
            if let Some(timer) = connection.switching_timer.take() { timer.abort(); }
            if let Some(socket) = connection.socket.take() { sockets.push(socket); }
            names.push((connection.name.clone(), was_connected));
        }
        (sockets, names)
    };
    for (name, was_connected) in names {
        integrations::set_obs_connected(&name, false).await;
        if was_connected { emit_event("event_obs_disconnected", &name, json!({"connected": false, "reason": "disconnect"})).await; }
    }
    for socket in sockets { socket.close(); }
}

async fn connect_single(name: String, config: ObsConfig) {
    let generation = {
        let mut state = state();
        state.connections.retain(|c| c.name != name);
        let generation = state.generation;
        state.connections.push(Connection { name: name.clone(), config: config.clone(), generation, connected: false, socket: None, scene_data: Vec::new(),
            audio_data: Map::new(), event_fetching: false, event_fetch_pending: false, switching: None, switching_timer: None, transition_active: false });
        generation
    };
    let attempt = tokio::time::timeout(CONNECT_TIMEOUT, ObsSocket::connect(&config.ip, config.port, &config.password)).await;
    let (socket, incoming) = match attempt {
        Ok(Ok(connected)) => connected,
        Ok(Err(error)) => { connection_failed(&name, &error).await; return; }
        Err(_) => { connection_failed(&name, &ObsError { code: -1, message: format!("OBS connection timeout after 5 seconds ({name})") }).await; return; }
    };
    let socket = Arc::new(socket);
    {
        let mut state = state();
        // A reconnect or a new `connect()` replaced this attempt while it was connecting.
        let Some(connection) = state.connection(&name).filter(|c| c.generation == generation) else { socket.close(); return };
        connection.connected = true;
        connection.socket = Some(socket);
    }
    runtime::spawn(run_events(name.clone(), generation, incoming));
    integrations::set_obs_connected(&name, true).await;
    log::success(&format!("obs client is ready: {name}"));
    emit_in_background("event_obs_connected", &name, json!({"connected": true}));
    let sync_name = name.clone();
    runtime::spawn(async move {
        if let Err(error) = reload_browsers(&sync_name).await { debug_error(&format!("obs browser source reload failed ({sync_name}), obs connection continues"), &error); }
    });
    runtime::spawn(async move {
        if let Err(error) = fetch_items(&name).await { debug_error(&format!("obs scene/audio fetch failed ({name}), obs connection continues"), &error); }
    });
}

async fn connection_failed(name: &str, error: &ObsError) {
    debug_error(&format!("obs connection failed events stage 1 ({name})"), error);
    integrations::set_obs_connected(name, false).await;
    reconnect(name);
}

fn reconnect(name: &str) {
    let mut guard = state();
    if guard.reconnects.contains_key(name) { return; }
    log::debug(&format!("reconnect obs {name} in 5 seconds..."));
    let key = name.to_owned();
    let name = name.to_owned();
    let task = runtime::spawn(async move {
        tokio::time::sleep(RECONNECT_DELAY).await;
        let known = {
            let mut state = state();
            state.reconnects.remove(&name);
            state.connection(&name).map(|c| c.config.clone())
        };
        let config = match known { Some(config) => Some(config), None => configs().await.into_iter().find(|(n, _)| *n == name).map(|(_, c)| c) };
        if let Some(config) = config { connect_single(name, config).await; }
    });
    guard.reconnects.insert(key, task.abort_handle());
}

async fn handle_error(name: &str, generation: u64, error: ObsError) {
    log::warn(&format!("obs disconnect ({name}): {} {}", error.code, error.message));
    {
        let mut state = state();
        let Some(connection) = state.connection(name).filter(|c| c.generation == generation && c.connected) else { return };
        connection.connected = false;
        connection.socket = None;
    }
    integrations::set_obs_connected(name, false).await;
    emit_in_background("event_obs_disconnected", name, json!({"connected": false, "reason": "connection_error", "errorCode": error.code, "errorMessage": error.message}));
    update_source_filters_safe();
    log::warn(&format!("reconnect obs {name} now..."));
    reconnect(name);
}

// ---- events ---------------------------------------------------------------------------------

/// Events after which the scene data is fetched again.
const REFETCH_EVENTS: [&str; 23] = [
    "CurrentProfileChanged", "CurrentSceneCollectionChanged", "SceneCollectionListChanged", "ProfileListChanged", "SceneCreated", "SceneRemoved",
    "SceneNameChanged", "SceneListChanged", "SceneItemCreated", "SceneItemRemoved", "SceneItemListReindexed", "InputNameChanged", "SourceFilterCreated",
    "SourceFilterRemoved", "SourceFilterNameChanged", "SourceFilterEnableStateChanged", "SourceFilterListReindexed", "CurrentProgramSceneChanged",
    "CurrentProgramSceneChangedCanvas", "CanvasCreated", "CanvasRemoved", "CanvasNameChanged", "CanvasListChanged",
];

/// `{outputActive, outputState, ...}` of the output events that only report started/stopped.
fn output_event(started: &'static str, stopped: &'static str, data: &Value, with_path: bool) -> Option<(&'static str, Value)> {
    let state = data["outputState"].as_str()?;
    let (config_name, active) = match state { "OBS_WEBSOCKET_OUTPUT_STARTED" => (started, true), "OBS_WEBSOCKET_OUTPUT_STOPPED" => (stopped, false), _ => return None };
    let mut event = json!({"outputActive": active, "outputState": state});
    if with_path { event["outputPath"] = data.get("outputPath").cloned().unwrap_or(Value::Null); }
    Some((config_name, event))
}

fn text(data: &Value, key: &str) -> String { data.get(key).filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default() }

async fn run_events(name: String, generation: u64, mut incoming: tokio::sync::mpsc::UnboundedReceiver<Incoming>) {
    while let Some(message) = incoming.recv().await {
        match message {
            Incoming::Closed(error) => { handle_error(&name, generation, error).await; return; }
            Incoming::Event { kind, data } => handle_event(&name, &kind, data),
        }
    }
}

fn handle_event(name: &str, kind: &str, data: Value) {
    let is_default = name == "default";
    match kind {
        "CurrentProgramSceneChangedCanvas" => program_scene_changed(name, &data),
        "SceneTransitionStarted" => {
            let mut state = state();
            if let Some(connection) = state.connection(name) {
                connection.transition_active = true;
                if connection.switching.is_some() { schedule_switching_clear(name, connection, 10_000); }
            }
        }
        "SceneTransitionEnded" => {
            if let Some(connection) = state().connection(name) { connection.transition_active = false; }
            clear_switching(name);
        }
        "CurrentProgramSceneChanged" => {
            let (uuid, scene) = (text(&data, "sceneUuid"), text(&data, "sceneName"));
            let active = state().connection(name).map(|c| (c.transition_active, c.switching.is_some()));
            match active {
                Some((true, _)) => mark_switching(name, &uuid, &scene, 10_000),
                Some((false, true)) => { if let Some(connection) = state().connection(name) { schedule_switching_clear(name, connection, 1_500); } }
                _ => {}
            }
            program_scene_changed(name, &data);
            emit_in_background("event_obs_scene_changed", name, json!({"sceneName": data.get("sceneName").cloned().unwrap_or(Value::Null), "sceneUuid": data.get("sceneUuid").cloned().unwrap_or(Value::Null)}));
            // The default connection ends a scene rotation when the program scene is not the one it set.
            if is_default { crate::rotating_scene::program_scene_changed(&text(&data, "sceneUuid")); }
        }
        "RecordStateChanged" => if let Some((config_name, event)) = output_event("event_obs_recording_started", "event_obs_recording_stopped", &data, true) { emit_in_background(config_name, name, event) },
        "StreamStateChanged" => if let Some((config_name, event)) = output_event("event_obs_streaming_started", "event_obs_streaming_stopped", &data, false) { emit_in_background(config_name, name, event) },
        "ReplayBufferStateChanged" => if let Some((config_name, event)) = output_event("event_obs_replay_buffer_started", "event_obs_replay_buffer_stopped", &data, false) { emit_in_background(config_name, name, event) },
        "VirtualcamStateChanged" => if let Some((config_name, event)) = output_event("event_obs_virtual_camera_started", "event_obs_virtual_camera_stopped", &data, false) { emit_in_background(config_name, name, event) },
        "StudioModeStateChanged" => {
            let enabled = js::truthy(&data["studioModeEnabled"]);
            emit_in_background(if enabled { "event_obs_studio_mode_enabled" } else { "event_obs_studio_mode_disabled" }, name, json!({"studioModeEnabled": enabled}));
        }
        "SceneItemEnableStateChanged" => scene_item_enabled(name, &data),
        "InputMuteStateChanged" => {
            let muted = js::truthy(&data["inputMuted"]);
            emit_in_background(if muted { "event_obs_input_muted" } else { "event_obs_input_unmuted" }, name,
                json!({"inputName": data.get("inputName").cloned().unwrap_or(Value::Null), "inputUuid": data.get("inputUuid").cloned().unwrap_or(Value::Null), "inputMuted": muted}));
            if is_default { update_audio(&text(&data, "inputUuid"), json!({"muted": data.get("inputMuted").cloned().unwrap_or(Value::Null)}), name); }
        }
        "InputVolumeChanged" if is_default => update_audio(&text(&data, "inputUuid"), json!({"volume": data}), name),
        "InputAudioBalanceChanged" if is_default => update_audio(&text(&data, "inputUuid"), json!({"balance": data.get("inputAudioBalance").cloned().unwrap_or(Value::Null)}), name),
        "CurrentProfileChanged" => emit_in_background("event_obs_profile_changed", name, json!({"profileName": data.get("profileName").cloned().unwrap_or(Value::Null)})),
        "CurrentSceneCollectionChanged" => emit_in_background("event_obs_scene_collection_changed", name, json!({"sceneCollectionName": data.get("sceneCollectionName").cloned().unwrap_or(Value::Null)})),
        _ => {}
    }
    if REFETCH_EVENTS.contains(&kind) { refetch(name); }
}

fn program_scene_changed(name: &str, data: &Value) {
    let mut state = state();
    let changed = state.connection(name).is_some_and(|c| scenes::apply_program_scene(&mut c.scene_data, &text(data, "sceneUuid"), &text(data, "sceneName")));
    if changed { publish_scenes(&mut state, name); }
}

fn scene_item_enabled(name: &str, data: &Value) {
    let (scene_uuid, scene_name, item_id) = (text(data, "sceneUuid"), text(data, "sceneName"), data["sceneItemId"].as_i64().unwrap_or(-1));
    let enabled = js::truthy(&data["sceneItemEnabled"]);
    let item = {
        let mut state = state();
        let Some(connection) = state.connection(name) else { return };
        let item = scenes::item_by_id(&connection.scene_data, &scene_uuid, item_id);
        let changed = scenes::apply_item_enabled(&mut connection.scene_data, &scene_uuid, &scene_name, item_id, enabled);
        if changed { publish_scenes(&mut state, name); }
        item
    };
    let field = |keys: [&str; 2]| item.as_ref().and_then(|item| keys.iter().find_map(|key| item.get(*key).filter(|v| !v.is_null()))).cloned().unwrap_or(Value::Null);
    emit_in_background(if enabled { "event_obs_scene_item_enabled" } else { "event_obs_scene_item_disabled" }, name, json!({
        "sceneName": data.get("sceneName").cloned().unwrap_or(Value::Null), "sceneUuid": data.get("sceneUuid").cloned().unwrap_or(Value::Null),
        "sceneItemId": data.get("sceneItemId").cloned().unwrap_or(Value::Null), "sceneItemEnabled": enabled,
        "sourceName": field(["name", "sourceName"]), "sourceUuid": field(["uuid", "sourceUuid"]),
    }));
}

/// A fetch during a running fetch only marks the data dirty and fetches once more afterwards, so
/// the final state always reflects the latest OBS change.
fn refetch(name: &str) {
    {
        let mut state = state();
        let Some(connection) = state.connection(name) else { return };
        if connection.event_fetching { connection.event_fetch_pending = true; return; }
        connection.event_fetching = true;
    }
    let name = name.to_owned();
    runtime::spawn(async move {
        loop {
            if let Some(connection) = state().connection(&name) { connection.event_fetch_pending = false; }
            if let Err(error) = fetch_items(&name).await { debug_error(&format!("obs event fetch failed ({name})"), &error); }
            let again = state().connection(&name).is_some_and(|c| c.event_fetch_pending);
            if !again { break; }
        }
        if let Some(connection) = state().connection(&name) { connection.event_fetching = false; }
    });
}

// ---- switching marks ------------------------------------------------------------------------

/// Marks a scene as "switching" for all panels until OBS reports the end of the transition.
fn mark_switching(name: &str, uuid: &str, scene: &str, timeout_ms: u64) {
    if uuid.is_empty() && scene.is_empty() { return; }
    let mut state = state();
    let Some(connection) = state.connection(name) else { return };
    // Switching to the live scene does nothing in OBS (no events).
    if !connection.transition_active && scenes::is_live(&connection.scene_data, uuid, scene) { return; }
    let target = (uuid.to_owned(), scene.to_owned());
    let changed = connection.switching.as_ref() != Some(&target);
    connection.switching = Some(target);
    schedule_switching_clear(name, connection, timeout_ms);
    if changed { publish_scenes(&mut state, name); }
}

fn schedule_switching_clear(name: &str, connection: &mut Connection, timeout_ms: u64) {
    if let Some(timer) = connection.switching_timer.take() { timer.abort(); }
    let name = name.to_owned();
    connection.switching_timer = Some(runtime::spawn(async move {
        tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
        clear_switching(&name);
    }).abort_handle());
}

fn clear_switching(name: &str) {
    let mut state = state();
    let Some(connection) = state.connection(name) else { return };
    if let Some(timer) = connection.switching_timer.take() { timer.abort(); }
    if connection.switching.take().is_none() { return; }
    publish_scenes(&mut state, name);
}

// ---- requests -------------------------------------------------------------------------------

/// TS `send`: a request to one OBS; a warning when it is not connected.
pub async fn send(method: &str, data: Option<Value>, connection_name: &str) -> Result<Value, ObsError> {
    let socket = {
        let mut state = state();
        match state.connection(connection_name).filter(|c| c.connected).and_then(|c| c.socket.clone()) {
            Some(socket) => socket,
            None => {
                if state.connection(connection_name).is_none() { log::warn(&format!("obs connection not found: {connection_name}")); }
                log::warn(&format!("obs {connection_name} is currently not connected"));
                return Ok(Value::Null);
            }
        }
    };
    let is_switch = method == "SetCurrentProgramScene";
    if is_switch {
        let payload = data.clone().unwrap_or(Value::Null);
        mark_switching(connection_name, &text(&payload, "sceneUuid"), &text(&payload, "sceneName"), 10_000);
    }
    let result = socket.call(method, data).await;
    if is_switch && result.is_err() { clear_switching(connection_name); }
    result
}

fn update_audio(input_uuid: &str, update: Value, name: &str) {
    let mut state = state();
    let Some(connection) = state.connection(name) else { return };
    if let Some(input) = connection.audio_data.get_mut(input_uuid) { scenes::merge(input, &update); }
    publish_audio(connection);
}

pub async fn reload_browsers(name: &str) -> Result<(), ObsError> {
    let Some(socket) = ({ let mut state = state(); state.connection(name).filter(|c| c.connected).and_then(|c| c.socket.clone()) }) else { return Ok(()) };
    log::regular(&format!("reload all obs browser sources ({name})"));
    let inputs = socket.call("GetInputList", Some(json!({"inputKind": "browser_source"}))).await?;
    for input in inputs["inputs"].as_array().into_iter().flatten() {
        socket.call("PressInputPropertiesButton", Some(json!({"inputUuid": input["inputUuid"], "propertyName": "refreshnocache"}))).await?;
    }
    Ok(())
}

/// TS `reloadAllBrowserScenes()` of the default connection, after boot and after a reload.
pub async fn reload_default_browsers() {
    if let Err(error) = reload_browsers("default").await { debug_error("obs browser source reload failed (default)", &error); }
}

// ---- fetching -------------------------------------------------------------------------------

type Defaults = Arc<tokio::sync::Mutex<HashMap<String, Value>>>;

async fn call_or(socket: &ObsSocket, request: &str, data: Option<Value>, context: &str) -> Option<Value> {
    match socket.call(request, data).await {
        Ok(value) => Some(value),
        Err(error) => { debug_error(context, &error); None }
    }
}

fn put(map: &mut Map<String, Value>, key: &str, value: Option<&Value>) { if let Some(value) = value { map.insert(key.to_owned(), value.clone()); } }

/// What all items of a canvas share.
struct ItemContext<'a> { socket: &'a ObsSocket, name: &'a str, canvas_uuid: &'a str, groups: &'a [String], defaults: &'a Defaults }

fn build_item<'a>(context: &'a ItemContext<'a>, item: &'a Value, parent_name: &'a str, parent_uuid: &'a str, depth: u64) -> BoxFuture<'a, Value> {
    let ItemContext { socket, name, canvas_uuid, groups, defaults } = *context;
    Box::pin(async move {
        let source_name = text(item, "sourceName");
        let source_uuid = text(item, "sourceUuid");
        let filters_list = if source_name.is_empty() { None } else {
            call_or(socket, "GetSourceFilterList", Some(json!({"sourceName": source_name})), &format!("failed to get obs source filters ({name}/{source_name})")).await
        };
        let filters = join_all(filters_list.as_ref().and_then(|l| l["filters"].as_array()).into_iter().flatten().map(|filter| async move {
            let kind = text(filter, "filterKind");
            let default_settings = filter_defaults(socket, name, &kind, defaults).await;
            let current = filter.get("filterSettings").filter(|s| s.is_object()).cloned().unwrap_or_else(|| json!({}));
            let mut settings = default_settings.as_object().cloned().unwrap_or_default();
            settings.extend(current.as_object().cloned().unwrap_or_default());
            let settings = Value::Object(settings);
            let mut out = Map::new();
            put(&mut out, "name", filter.get("filterName"));
            put(&mut out, "filterName", filter.get("filterName"));
            out.insert("kind".into(), json!(kind));
            out.insert("filterKind".into(), json!(kind));
            put(&mut out, "enabled", filter.get("filterEnabled"));
            put(&mut out, "filterEnabled", filter.get("filterEnabled"));
            out.insert("settings".into(), settings.clone());
            out.insert("filterSettings".into(), settings);
            out.insert("defaultSettings".into(), default_settings);
            out.insert("currentSettings".into(), current);
            Value::Object(out)
        })).await;

        let is_group = groups.contains(&source_name);
        let mut children = Vec::new();
        if is_group {
            let listed = if source_name.is_empty() { None } else {
                let mut request = json!({"sceneName": source_name});
                if !canvas_uuid.is_empty() { request["canvasUuid"] = json!(canvas_uuid); }
                call_or(socket, "GetGroupSceneItemList", Some(request), &format!("failed to get obs group items ({name}/{source_name})")).await
            };
            let child_items = listed.and_then(|l| l.get("sceneItems").and_then(Value::as_array).cloned()).unwrap_or_default();
            children = join_all(child_items.iter().map(|child| build_item(context, child, &source_name, &source_uuid, depth + 1))).await;
        }
        let enabled = item.get("sceneItemEnabled") != Some(&Value::Bool(false));
        let mut out = Map::new();
        put(&mut out, "id", item.get("sceneItemId"));
        put(&mut out, "sceneItemId", item.get("sceneItemId"));
        out.insert("uuid".into(), json!(source_uuid));
        out.insert("sourceUuid".into(), json!(source_uuid));
        out.insert("name".into(), json!(source_name));
        out.insert("sourceName".into(), json!(source_name));
        put(&mut out, "sourceType", item.get("sourceType"));
        put(&mut out, "inputKind", item.get("inputKind"));
        put(&mut out, "transform", item.get("sceneItemTransform"));
        out.insert("sceneItemEnabled".into(), json!(enabled));
        out.insert("enabled".into(), json!(enabled));
        put(&mut out, "sceneItemLocked", item.get("sceneItemLocked"));
        out.insert("isGroup".into(), json!(is_group));
        out.insert("children".into(), Value::Array(children));
        out.insert("depth".into(), json!(depth));
        out.insert("parentSceneName".into(), json!(parent_name));
        out.insert("parentSceneUuid".into(), json!(parent_uuid));
        out.insert("canvasUuid".into(), json!(canvas_uuid));
        out.insert("filters".into(), Value::Array(filters));
        Value::Object(out)
    })
}

async fn filter_defaults(socket: &ObsSocket, name: &str, kind: &str, cache: &Defaults) -> Value {
    if kind.is_empty() { return json!({}); }
    if let Some(cached) = cache.lock().await.get(kind) { return cached.clone(); }
    let settings = call_or(socket, "GetSourceFilterDefaultSettings", Some(json!({"filterKind": kind})), &format!("failed to get obs source filter defaults ({name}/{kind})")).await
        .and_then(|response| response.get("defaultFilterSettings").cloned()).unwrap_or_else(|| json!({}));
    cache.lock().await.insert(kind.to_owned(), settings.clone());
    settings
}

async fn fetch_scenes(socket: &ObsSocket, name: &str) -> Result<Vec<Value>, ObsError> {
    let canvases = match call_or(socket, "GetCanvasList", None, &format!("GetCanvasList unavailable or failed ({name}), fallback to default canvas")).await
        .and_then(|response| response["canvases"].as_array().cloned()).filter(|list| !list.is_empty()) {
        Some(list) => list,
        None => vec![json!({"canvasIndex": 0, "canvasName": "Default", "canvasUuid": ""})],
    };
    let defaults: Defaults = Default::default();
    let mut result = Vec::new();
    for canvas in &canvases {
        let canvas_uuid = text(canvas, "canvasUuid");
        let canvas_name = canvas.get("canvasName").filter(|v| !v.is_null()).map_or("Default".to_owned(), js::to_string);
        let canvas_index = canvas.get("canvasIndex").cloned().unwrap_or_else(|| json!(result.len()));
        let with_canvas = |mut request: Value| { if !canvas_uuid.is_empty() { request["canvasUuid"] = json!(canvas_uuid); } request };

        let program = call_or(socket, "GetCurrentProgramScene", Some(with_canvas(json!({}))), &format!("failed to get current obs program scene ({name})")).await;
        let (program_uuid, program_name) = program.as_ref().map_or((String::new(), String::new()), |p| (text(p, "currentProgramSceneUuid"), text(p, "currentProgramSceneName")));
        let listed = socket.call("GetSceneList", Some(with_canvas(json!({})))).await?;
        let groups: Vec<String> = call_or(socket, "GetGroupList", Some(with_canvas(json!({}))), &format!("failed to get obs group list ({name})")).await
            .and_then(|response| response["groups"].as_array().cloned()).unwrap_or_default().iter()
            .map(|group| match group {
                Value::String(name) => name.clone(),
                other => ["groupName", "sceneName", "name"].iter().find_map(|key| other.get(*key).filter(|v| !v.is_null())).map(js::to_string).unwrap_or_default(),
            }).filter(|group| !group.is_empty()).collect();

        let context = ItemContext { socket, name, canvas_uuid: &canvas_uuid, groups: &groups, defaults: &defaults };
        let mut scene_list = Vec::new();
        for scene in listed["scenes"].as_array().into_iter().flatten() {
            let scene_uuid = text(scene, "sceneUuid");
            let scene_name = text(scene, "sceneName");
            let items = socket.call("GetSceneItemList", Some(with_canvas(json!({"sceneUuid": scene_uuid})))).await?;
            let built = join_all(items["sceneItems"].as_array().into_iter().flatten()
                .map(|item| build_item(&context, item, &scene_name, &scene_uuid, 0))).await;
            let active = (!program_uuid.is_empty() && scene_uuid == program_uuid) || (!program_name.is_empty() && scene_name == program_name);
            let mut out = Map::new();
            put(&mut out, "index", scene.get("sceneIndex"));
            out.insert("name".into(), json!(scene_name));
            out.insert("uuid".into(), json!(scene_uuid));
            out.insert("canvas".into(), json!(canvas_name));
            out.insert("canvasUuid".into(), json!(canvas_uuid));
            out.insert("active".into(), json!(active));
            out.insert("items".into(), Value::Array(built));
            scene_list.push(Value::Object(out));
        }
        let mut out = Map::new();
        out.insert("index".into(), canvas_index);
        out.insert("name".into(), json!(canvas_name));
        out.insert("uuid".into(), json!(canvas_uuid));
        put(&mut out, "width", canvas.get("canvasWidth"));
        put(&mut out, "height", canvas.get("canvasHeight"));
        out.insert("scenes".into(), Value::Array(scene_list));
        result.push(Value::Object(out));
    }
    Ok(result)
}

async fn fetch_audio(socket: &ObsSocket, name: &str) -> Result<Map<String, Value>, ObsError> {
    const OBS_SOURCE_AUDIO: i64 = 1 << 1;
    let list = socket.call("GetInputList", None).await?;
    let mut audio = Map::new();
    for input in list["inputs"].as_array().into_iter().flatten().filter(|i| i["inputKindCaps"].as_i64().unwrap_or(0) & OBS_SOURCE_AUDIO != 0) {
        let request = Some(json!({"inputUuid": input["inputUuid"]}));
        let (Ok(volume), Ok(muted), Ok(balance)) = (
            socket.call("GetInputVolume", request.clone()).await,
            socket.call("GetInputMute", request.clone()).await,
            socket.call("GetInputAudioBalance", request).await,
        ) else { continue };
        let active = match call_or(socket, "GetSourceActive", Some(json!({"sourceUuid": input["inputUuid"]})), &format!("failed to get obs source active state ({name}/{})", text(input, "inputName"))).await {
            Some(source) => js::truthy(&source["videoActive"]) || js::truthy(&source["videoShowing"]),
            None => false,
        };
        let mut entry = input.as_object().cloned().unwrap_or_default();
        entry.insert("volume".into(), volume);
        entry.insert("muted".into(), muted.get("inputMuted").cloned().unwrap_or(Value::Null));
        entry.insert("balance".into(), balance.get("inputAudioBalance").cloned().unwrap_or(Value::Null));
        entry.insert("active".into(), json!(active));
        audio.insert(text(input, "inputUuid"), Value::Object(entry));
    }
    Ok(audio)
}

/// Reads all canvases, scenes, items, filters and audio inputs and publishes them (TS `fetchItems`).
pub async fn fetch_items(name: &str) -> Result<(), ObsError> {
    let Some(socket) = ({ let mut state = state(); state.connection(name).filter(|c| c.connected).and_then(|c| c.socket.clone()) }) else { return Ok(()) };
    log::notice(&format!("dump all obs canvases, scenes and items ({name})"));
    let data = fetch_scenes(&socket, name).await?;
    {
        let mut state = state();
        if let Some(connection) = state.connection(name) { connection.scene_data = data; }
        publish_scenes(&mut state, name);
    }
    log::notice(&format!("dump all obs audio sources ({name})"));
    let audio = fetch_audio(&socket, name).await?;
    let mut state = state();
    if let Some(connection) = state.connection(name) {
        connection.audio_data = audio;
        publish_audio(connection);
    }
    Ok(())
}

#[cfg(test)]
mod fake;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Uuid of the scene OBS reports as live; the test changes it together with the event.
    static PROGRAM: Mutex<&str> = Mutex::new("s1");

    fn answer(kind: &str, data: &Value) -> Result<Value, (i64, String)> {
        Ok(match kind {
            "GetCanvasList" => return Err((204, "unknown request".into())),
            "GetCurrentProgramScene" => { let uuid = *PROGRAM.lock().unwrap(); json!({"currentProgramSceneName": if uuid == "s1" { "Main" } else { "Other" }, "currentProgramSceneUuid": uuid}) }
            "GetSceneList" => json!({"scenes": [{"sceneIndex": 1, "sceneName": "Other", "sceneUuid": "s2"}, {"sceneIndex": 0, "sceneName": "Main", "sceneUuid": "s1"}]}),
            "GetGroupList" => json!({"groups": ["Group"]}),
            "GetSceneItemList" if data["sceneUuid"] == "s1" => json!({"sceneItems": [
                {"sceneItemId": 1, "sourceName": "Cam", "sourceUuid": "u1", "sourceType": "OBS_SOURCE_TYPE_INPUT", "inputKind": "v4l2_input", "sceneItemEnabled": true, "sceneItemLocked": false, "sceneItemTransform": {"positionX": 1}},
                {"sceneItemId": 2, "sourceName": "Group", "sourceUuid": "g1", "sourceType": "OBS_SOURCE_TYPE_SCENE", "sceneItemEnabled": false}]}),
            "GetSceneItemList" => json!({"sceneItems": []}),
            "GetGroupSceneItemList" => json!({"sceneItems": [{"sceneItemId": 5, "sourceName": "Inner", "sourceUuid": "u5"}]}),
            "GetSourceFilterList" if data["sourceName"] == "Cam" => json!({"filters": [{"filterName": "Color", "filterKind": "color_filter", "filterEnabled": true, "filterSettings": {"gamma": 1}}]}),
            "GetSourceFilterList" => json!({"filters": []}),
            "GetSourceFilterDefaultSettings" => json!({"defaultFilterSettings": {"gamma": 0, "contrast": 0}}),
            "GetInputList" => json!({"inputs": [{"inputName": "Mic", "inputUuid": "i1", "inputKind": "pulse_input_capture", "inputKindCaps": 2}, {"inputName": "Text", "inputUuid": "i2", "inputKindCaps": 0}]}),
            "GetInputVolume" => json!({"inputVolumeMul": 1.0, "inputVolumeDb": 0.0}),
            "GetInputMute" => json!({"inputMuted": false}),
            "GetInputAudioBalance" => json!({"inputAudioBalance": 0.5}),
            "GetSourceActive" => json!({"videoActive": true, "videoShowing": false}),
            _ => return Err((600, format!("unexpected {kind}"))),
        })
    }

    async fn eventually(check: impl Fn() -> bool) {
        for _ in 0..100 { if check() { return; } tokio::time::sleep(Duration::from_millis(20)).await; }
        panic!("condition not reached");
    }

    /// One OBS named `test` that is not part of any stored configuration: scene and audio data are
    /// fetched, published as snapshots and kept in step with events.
    #[tokio::test]
    async fn scenes_and_audio_are_fetched_published_and_updated() {
        let (port, events) = fake::start(Box::new(answer)).await;
        let (socket, incoming) = ObsSocket::connect("127.0.0.1", port, "").await.unwrap();
        state().connections.push(Connection { name: "test".into(), config: ObsConfig { ip: "127.0.0.1".into(), port, password: String::new() }, generation: 0, connected: true,
            socket: Some(Arc::new(socket)), scene_data: Vec::new(), audio_data: Map::new(), event_fetching: false, event_fetch_pending: false, switching: None, switching_timer: None, transition_active: false });
        runtime::spawn(run_events("test".into(), 0, incoming));

        fetch_items("test").await.unwrap();
        let published = || registry::get().snapshots_of("notify_obs_scene_update_named").into_iter().find(|v| v["connection"] == "test").unwrap();
        let canvas = published()["scenes"][0].clone();
        assert_eq!(canvas, json!({"index": 0, "name": "Default", "uuid": "", "scenes": canvas["scenes"].clone()}), "no canvas list: the default canvas, without size");
        let main = &canvas["scenes"][1];
        assert_eq!((main["name"].clone(), main["active"].clone(), canvas["scenes"][0]["active"].clone()), (json!("Main"), json!(true), json!(false)));
        let cam = &main["items"][0];
        assert_eq!(cam["transform"], json!({"positionX": 1}));
        assert_eq!(cam["filters"][0], json!({"name": "Color", "filterName": "Color", "kind": "color_filter", "filterKind": "color_filter", "enabled": true, "filterEnabled": true,
            "settings": {"gamma": 1, "contrast": 0}, "filterSettings": {"gamma": 1, "contrast": 0}, "defaultSettings": {"gamma": 0, "contrast": 0}, "currentSettings": {"gamma": 1}}));
        let group = &main["items"][1];
        assert_eq!((group["isGroup"].clone(), group["enabled"].clone(), group["children"][0]["name"].clone(), group["children"][0]["depth"].clone(), group["children"][0]["parentSceneName"].clone()),
            (json!(true), json!(false), json!("Inner"), json!(1), json!("Group")));
        let audio = registry::get().snapshots_of("notify_obs_audio_update_named").into_iter().find(|v| v["connection"] == "test").unwrap();
        assert_eq!(audio["audio"].as_object().unwrap().keys().collect::<Vec<_>>(), ["i1"], "only inputs with audio");
        assert_eq!(audio["audio"]["i1"], json!({"inputName": "Mic", "inputUuid": "i1", "inputKind": "pulse_input_capture", "inputKindCaps": 2,
            "volume": {"inputVolumeMul": 1.0, "inputVolumeDb": 0.0}, "muted": false, "balance": 0.5, "active": true}));

        // The program scene changes: marked live right away, before any refetch.
        *PROGRAM.lock().unwrap() = "s2";
        events.send(("CurrentProgramSceneChangedCanvas".into(), json!({"sceneName": "Other", "sceneUuid": "s2"}))).unwrap();
        eventually(|| published()["scenes"][0]["scenes"][0]["active"] == true).await;
        assert_eq!(published()["scenes"][0]["scenes"][1]["active"], false);

        assert_eq!(send("GetVersion", None, "test").await.unwrap_err().code, 600);
        assert_eq!(send("GetVersion", None, "missing").await.unwrap(), Value::Null, "an unknown connection is only a warning");
        state().connections.retain(|c| c.name != "test");
    }
}
