//! The Yolobox video mixer (TS `clients/yolobox/YoloboxClient.ts`). The device is looked up on the
//! local network (port 8887); `authenticate`, `heartbeat`, `postOrder` and four data endpoints are
//! WebSockets on it. Data pushed by the device is published as `notify_yolobox_update`, commands go
//! out over the `postOrder` socket, and a heartbeat every 500 ms drops a dead device.
pub mod api;
pub mod macro_task;
pub mod network;
pub mod preview;

use crate::{config, integrations, internal::{log, runtime}, macros::{context, js}, server::registry, twitch::events::trigger_configured_event};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Map, Value};
use std::{sync::{atomic::{AtomicBool, Ordering}, Arc, LazyLock, Mutex, MutexGuard}, time::Duration};
use tokio::{sync::{mpsc, oneshot, watch}, task::AbortHandle, time::timeout};
use tokio_tungstenite::{connect_async, tungstenite::Message};

const AUTH: &str = "/remote/controller/authenticate";
const COMMAND: &str = "/remote/controller/postOrder";
const HEARTBEAT: &str = "/remote/controller/heartbeat";
const DATA: [&str; 4] = ["/remote/controller/getDirectorList", "/remote/controller/getMaterialList", "/remote/controller/getMixerList", "/remote/controller/getLiveStatus"];
const RECONNECT_DELAY: Duration = Duration::from_secs(5);
const ENDPOINT_TIMEOUT: Duration = Duration::from_secs(2);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_millis(200);

#[cfg(not(test))]
fn device_port() -> u16 { 8887 }

/// The tests talk to a fake device on this port (the discard port, where nothing listens, by default).
#[cfg(test)]
pub static TEST_PORT: Mutex<u16> = Mutex::new(9);

#[cfg(test)]
fn device_port() -> u16 { *TEST_PORT.lock().unwrap_or_else(|e| e.into_inner()) }

/// A connected endpoint: what to send, and the task that reads it (aborting it closes the socket).
struct Socket { outgoing: mpsc::UnboundedSender<String>, task: AbortHandle }

struct Heartbeat { outgoing: mpsc::UnboundedSender<String>, replies: Arc<watch::Sender<u64>> }

#[derive(Default)]
struct Client {
    /// Bumped by every reset; sockets and connects of an older generation are dropped.
    generation: u64,
    connected: bool,
    device: String,
    data: Map<String, Value>,
    sockets: Vec<AbortHandle>,
    command: Option<mpsc::UnboundedSender<String>>,
    heartbeat: Option<Heartbeat>,
    reconnect: Option<AbortHandle>,
}

static CLIENT: LazyLock<Mutex<Client>> = LazyLock::new(Default::default);
/// `integrations.yolobox.enabled`, for the template data (which must not read files).
static STARTED: AtomicBool = AtomicBool::new(false);
static ENABLED: AtomicBool = AtomicBool::new(false);

fn client() -> MutexGuard<'static, Client> { CLIENT.lock().unwrap_or_else(|e| e.into_inner()) }

pub fn get_data() -> Value { Value::Object(client().data.clone()) }

pub fn get_ip() -> String { client().device.clone() }

/// Boot: the panels get an empty state, and macros get `yolobox` in their template data.
/// The dashboard section of the cloud snapshot (TS `getRemoteDashboardSnapshot`): `ip` and `data` are
/// `null` until `init()`, as TS before the client exists.
pub fn dashboard() -> Value {
    let started = STARTED.load(Ordering::Relaxed);
    json!({"connection": crate::connection::all().get("yolobox").cloned().unwrap_or(Value::Null),
        "ip": if started { json!(get_ip()) } else { Value::Null }, "data": if started { get_data() } else { Value::Null }})
}

pub fn init() {
    STARTED.store(true, Ordering::Relaxed);
    registry::notify("notify_yolobox_update", json!({}));
    context::register("yolobox", |_| {
        let client = client();
        let mut template = client.data.clone();
        template.insert("enabled".into(), json!(ENABLED.load(Ordering::Relaxed)));
        template.insert("connected".into(), json!(integrations::yolobox_connected()));
        template.insert("device".into(), json!(client.device));
        template.insert("data".into(), Value::Object(client.data.clone()));
        Value::Object(template)
    });
}

/// `(enabled, additional devices)` as TS `getYoloboxConfig`: the integration if it has an `enabled`
/// key, else the `[yolobox]` section of the `.env` of older installs.
async fn settings() -> (bool, Vec<String>) {
    let section = config::integrations::section("yolobox").await;
    if let Some(enabled) = section.get("enabled") {
        ENABLED.store(js::truthy(enabled), Ordering::Relaxed);
        let devices = section.get("additionalDevices").and_then(Value::as_array).map(|list| list.iter().map(js::to_string).collect()).unwrap_or_default();
        return (js::truthy(enabled), devices);
    }
    ENABLED.store(false, Ordering::Relaxed);
    let legacy = config::try_get().and_then(|config| config.section("yolobox")).is_some_and(|values| values.get("enable").is_some_and(|value| !value.is_empty()));
    (legacy, Vec::new())
}

/// Opens one endpoint. A failed handshake gives `None`. With `check` the first JSON message is
/// awaited for up to 2 s, and a silent or closed socket is kept either way (as TS does).
async fn connect_endpoint(device: &str, endpoint: &str, check: bool, on_message: impl Fn(Value) + Send + 'static) -> Option<Socket> {
    log::debug(&format!("connect yolobox endpoint: {endpoint}"));
    let url = format!("ws://{device}:{}{endpoint}", device_port());
    let (stream, _) = timeout(ENDPOINT_TIMEOUT, connect_async(url)).await.ok()?.ok()?;
    let (mut sink, mut source) = stream.split();
    let (outgoing, mut queue) = mpsc::unbounded_channel::<String>();
    let (valid_tx, valid_rx) = oneshot::channel::<()>();
    let task = runtime::spawn(async move {
        let mut valid = Some(valid_tx);
        // Sockets that are only read (the data endpoints) drop their sender: that must not close them.
        let mut sending = true;
        loop {
            tokio::select! {
                message = source.next() => match message {
                    Some(Ok(Message::Text(text))) => {
                        let Ok(value) = serde_json::from_str::<Value>(text.as_str()) else { continue };
                        if js::truthy(&value) { if let Some(valid) = valid.take() { let _ = valid.send(()); } }
                        on_message(value);
                    }
                    Some(Ok(_)) => {}
                    _ => break,
                },
                text = queue.recv(), if sending => match text {
                    Some(text) => if sink.send(Message::Text(text.into())).await.is_err() { break },
                    None => sending = false,
                },
            }
        }
    });
    if check { let _ = timeout(ENDPOINT_TIMEOUT, valid_rx).await; }
    Some(Socket { outgoing, task: task.abort_handle() })
}

/// Keeps `socket` for the generation, or closes it when a reset happened meanwhile.
fn attach(generation: u64, socket: &Socket) -> bool {
    let mut client = client();
    if client.generation != generation { socket.task.abort(); return false; }
    client.sockets.push(socket.task.clone());
    true
}

/// Starts the scan and connects the first device that answers; retries in 5 s when there is none.
pub async fn connect() {
    let (enabled, additional) = settings().await;
    if let Some(timer) = client().reconnect.take() { timer.abort(); }
    let generation = reset_state().await;
    if !enabled { log::debug("Yolobox Config not found, disable Yolobox Client"); return; }

    let found = network::scan(device_port(), &additional).await;
    if client().generation != generation { return; }
    for device in found {
        if !client().device.is_empty() { continue; }
        let Some(test) = connect_endpoint(&device, AUTH, true, |_| {}).await else { continue };
        if !attach(generation, &test) { return; }
        client().device = device;
        init_connections(generation).await;
    }
    if client().generation != generation { return; }
    if !client().device.is_empty() { log::success(&format!("Yolobox {} connected", get_ip())); return; }
    log::debug("no yolobox devices found, retry in 5 sec");
    schedule_reconnect();
}

fn schedule_reconnect() {
    let mut state = client();
    if state.reconnect.is_some() { return; }
    let timer = runtime::spawn(async {
        tokio::time::sleep(RECONNECT_DELAY).await;
        client().reconnect = None;
        connect().await;
    });
    state.reconnect = Some(timer.abort_handle());
}

pub async fn disconnect() {
    if let Some(timer) = client().reconnect.take() { timer.abort(); }
    reset_state().await;
}

/// TS `resetState`. Returns the new generation. The panels are not told (the last state stays until
/// new data arrives), but the connection flag and the disconnected event are.
async fn reset_state() -> u64 {
    let (was_connected, device, generation) = {
        let mut client = client();
        let (was_connected, device) = (client.connected, std::mem::take(&mut client.device));
        client.connected = false;
        client.data.clear();
        for socket in client.sockets.drain(..) { socket.abort(); }
        client.command = None;
        client.heartbeat = None;
        client.generation += 1;
        (was_connected, device, client.generation)
    };
    integrations::set_yolobox_connected(false).await;
    if was_connected { runtime::spawn(emit_event("event_yolobox_disconnected", false, device)); }
    generation
}

async fn init_connections(generation: u64) {
    let device = get_ip();
    if let Some(auth) = connect_endpoint(&device, AUTH, true, |_| {}).await { if !attach(generation, &auth) { return; } }

    let replies = Arc::new(watch::channel(0u64).0);
    let beats = replies.clone();
    if let Some(socket) = connect_endpoint(&device, HEARTBEAT, true, move |_| { beats.send_modify(|count| *count += 1); }).await {
        if !attach(generation, &socket) { return; }
        client().heartbeat = Some(Heartbeat { outgoing: socket.outgoing, replies });
    }
    if let Some(socket) = connect_endpoint(&device, COMMAND, true, |_| {}).await {
        if !attach(generation, &socket) { return; }
        client().command = Some(socket.outgoing);
    }
    for endpoint in DATA {
        let host = device.clone();
        let Some(socket) = connect_endpoint(&device, endpoint, false, move |message| store(generation, &host, &message)).await else { continue };
        if !attach(generation, &socket) { return; }
    }

    {
        let mut client = client();
        if client.generation != generation { return; }
        client.connected = true;
    }
    integrations::set_yolobox_connected(true).await;
    runtime::spawn(emit_event("event_yolobox_connected", true, device));
}

/// A data message of the device: `{code: 200, data: {api, result}}`, kept under the endpoint's name.
fn store(generation: u64, device: &str, message: &Value) {
    if message["code"] != 200 { return; }
    let Some(key) = message["data"]["api"].as_str().map(|api| api.replacen("/remote/controller/get", "", 1)) else { return };
    let snapshot = {
        let mut client = client();
        if client.generation != generation { return; }
        client.data.insert("http".into(), json!(format!("http://{device}:8080")));
        client.data.insert("ws".into(), json!(format!("ws://{device}:8080")));
        match message["data"].get("result") { Some(result) => { client.data.insert(key, result.clone()); } None => { client.data.shift_remove(&key); } }
        Value::Object(client.data.clone())
    };
    registry::notify("notify_yolobox_update", snapshot);
}

/// TS `checkConnection` (every 500 ms): the heartbeat socket must answer within 200 ms, else the
/// device is dropped and searched again.
pub async fn check_connection() {
    let (outgoing, mut replies) = {
        let client = client();
        match (&client.heartbeat, client.connected) { (Some(heartbeat), true) => (heartbeat.outgoing.clone(), heartbeat.replies.subscribe()), _ => return }
    };
    let alive = outgoing.send(json!({"alive": true}).to_string()).is_ok() && timeout(HEARTBEAT_TIMEOUT, replies.changed()).await.is_ok_and(|changed| changed.is_ok());
    log::debug("check heartbeat yolobox");
    if !alive {
        integrations::set_yolobox_connected(false).await;
        connect().await;
    }
}

/// The scheduler of TS `initialSchedulers`.
pub fn start_heartbeat() {
    runtime::spawn(async {
        let mut ticker = tokio::time::interval(Duration::from_millis(500));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop { ticker.tick().await; runtime::spawn(check_connection()); }
    });
}

/// Sends an order; dropped silently while not connected.
pub fn send_command(data: &Value) {
    let client = client();
    if !client.connected { return; }
    if let Some(command) = &client.command { let _ = command.send(data.to_string()); }
}

async fn emit_event(config_name: &'static str, connected: bool, device: String) {
    // Events are macros, which need the cache: without it (tests) there is nothing to run.
    if crate::cache::try_get_cache().is_none() { return; }
    let event = json!({"connected": connected, "device": device});
    let mut variables = event.as_object().cloned().unwrap_or_default();
    variables.insert("event".into(), event);
    variables.insert("yolobox".into(), json!({"connected": connected, "device": device}));
    let label = format!("Yolobox: {}", config_name.trim_start_matches("event_yolobox_").replace('_', " "));
    trigger_configured_event(config_name, variables, Some(label)).await;
}

/// A connected client without a device, for the tests of what is sent to it: its data, and the
/// orders it sends. Every call starts from a clean client.
#[cfg(test)]
pub fn fake_connected(data: Value) -> mpsc::UnboundedReceiver<String> {
    let (sender, receiver) = mpsc::unbounded_channel();
    let mut client = client();
    *client = Client::default();
    client.connected = true;
    client.command = Some(sender);
    client.data = data.as_object().cloned().unwrap_or_default();
    receiver
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::integrations::{TEST_PATH, TEST_SERIAL};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    /// A fake device: every endpoint greets, the data endpoints push a list, the heartbeat answers
    /// (unless silent) and the orders of `postOrder` are recorded.
    struct Device { port: u16, orders: Arc<Mutex<Vec<String>>>, silent: Arc<AtomicBool>, task: tokio::task::JoinHandle<()> }

    impl Device {
        async fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (orders, silent) = (Arc::new(Mutex::new(Vec::new())), Arc::new(AtomicBool::new(false)));
            let (recorded, quiet) = (orders.clone(), silent.clone());
            let task = tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else { return };
                    let (recorded, quiet) = (recorded.clone(), quiet.clone());
                    tokio::spawn(async move {
                        let mut path = String::new();
                        let Ok(mut socket) = tokio_tungstenite::accept_hdr_async(stream, |request: &Request, response: Response| { path = request.uri().path().to_owned(); Ok(response) }).await else { return };
                        let _ = socket.send(Message::Text(r#"{"code":200}"#.into())).await;
                        if DATA.contains(&path.as_str()) {
                            let _ = socket.send(Message::Text(json!({"code": 200, "data": {"api": path, "result": [{"id": 1, "volume": 0.5}]}}).to_string().into())).await;
                        }
                        while let Some(Ok(message)) = socket.next().await {
                            let Message::Text(text) = message else { continue };
                            if path == HEARTBEAT && !quiet.load(Ordering::Relaxed) { let _ = socket.send(Message::Text(r#"{"alive":true}"#.into())).await; }
                            if path == COMMAND { recorded.lock().unwrap().push(text.as_str().to_owned()); }
                        }
                    });
                }
            });
            Self { port, orders, silent, task }
        }
    }

    struct Sandbox(std::path::PathBuf);

    impl Sandbox {
        fn new(document: Value, port: u16) -> Self {
            let path = std::env::temp_dir().join(format!("streambot-yolobox-doc-{}.json", uuid::Uuid::new_v4()));
            std::fs::write(&path, document.to_string()).unwrap();
            *TEST_PATH.lock().unwrap() = Some(path.clone());
            *TEST_PORT.lock().unwrap() = port;
            Self(path)
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            *TEST_PATH.lock().unwrap() = None;
            *TEST_PORT.lock().unwrap() = 9;
            let mut client = client();
            for socket in client.sockets.drain(..) { socket.abort(); }
            if let Some(timer) = client.reconnect.take() { timer.abort(); }
            *client = Client::default();
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn enabled(port: u16) -> Sandbox { Sandbox::new(json!({"yolobox": {"enabled": true, "additionalDevices": ["127.0.0.1"]}}), port) }

    #[test]
    fn the_tests_never_use_the_real_port() {
        assert_ne!(device_port(), 8887);
        assert!(network::ranges().is_empty());
    }

    #[tokio::test]
    async fn a_device_is_connected_read_and_commanded() {
        let _serial = TEST_SERIAL.lock().await;
        let device = Device::start().await;
        let _sandbox = enabled(device.port);
        connect().await;
        assert_eq!((get_ip(), integrations::yolobox_connected(), client().connected), ("127.0.0.1".to_owned(), true, true));
        for _ in 0..40 {
            if get_data().as_object().is_some_and(|data| data.len() == 6) { break; }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let data = get_data();
        assert_eq!(data["http"], "http://127.0.0.1:8080");
        assert_eq!(data["MixerList"], json!([{"id": 1, "volume": 0.5}]));
        assert_eq!(data.as_object().unwrap().keys().filter(|key| key.as_str() != "http" && key.as_str() != "ws").count(), 4);
        send_command(&json!({"orderID": "order_live_status", "data": {"status": "start"}}));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(*device.orders.lock().unwrap(), [r#"{"orderID":"order_live_status","data":{"status":"start"}}"#]);
        check_connection().await;
        assert!(client().connected, "a live heartbeat keeps the device");
        disconnect().await;
        assert_eq!((get_ip(), integrations::yolobox_connected(), get_data()), (String::new(), false, json!({})));
        send_command(&json!({"orderID": "x"}));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(device.orders.lock().unwrap().len(), 1, "nothing is sent while disconnected");
        device.task.abort();
    }

    #[tokio::test]
    async fn a_silent_heartbeat_drops_the_device() {
        let _serial = TEST_SERIAL.lock().await;
        let device = Device::start().await;
        let sandbox = enabled(device.port);
        connect().await;
        assert!(client().connected);
        device.silent.store(true, Ordering::Relaxed);
        std::fs::write(&sandbox.0, json!({"yolobox": {"enabled": false}}).to_string()).unwrap();
        check_connection().await;
        assert_eq!((client().connected, integrations::yolobox_connected()), (false, false));
        assert!(client().reconnect.is_none(), "a disabled client does not retry");
        device.task.abort();
    }

    #[tokio::test]
    async fn without_a_device_it_retries_and_a_disabled_client_does_nothing() {
        let _serial = TEST_SERIAL.lock().await;
        let _sandbox = enabled(1);
        connect().await;
        assert!(!client().connected && client().reconnect.is_some());
        connect().await;
        assert!(client().reconnect.is_some(), "one timer at a time");
        std::fs::write(TEST_PATH.lock().unwrap().clone().unwrap(), json!({"yolobox": {"enabled": false}}).to_string()).unwrap();
        connect().await;
        assert!(client().reconnect.is_none() && !ENABLED.load(Ordering::Relaxed));
        std::fs::write(TEST_PATH.lock().unwrap().clone().unwrap(), "{}").unwrap();
        assert_eq!(settings().await, (false, vec![]));
    }

    #[tokio::test]
    async fn data_messages_need_code_200() {
        let _serial = TEST_SERIAL.lock().await;
        let mut state = client();
        *state = Client { generation: 77, ..Client::default() };
        drop(state);
        store(77, "1.2.3.4", &json!({"code": 500, "data": {"api": "/remote/controller/getMixerList", "result": 1}}));
        store(76, "1.2.3.4", &json!({"code": 200, "data": {"api": "/remote/controller/getMixerList", "result": 1}}));
        assert_eq!(get_data(), json!({}));
        store(77, "1.2.3.4", &json!({"code": 200, "data": {"api": "/remote/controller/getLiveStatus", "result": {"live": true}}}));
        assert_eq!(get_data(), json!({"http": "http://1.2.3.4:8080", "ws": "ws://1.2.3.4:8080", "LiveStatus": {"live": true}}));
        *client() = Client::default();
    }
}
