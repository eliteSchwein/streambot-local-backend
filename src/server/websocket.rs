use axum::{
    extract::{ws::{Message, Utf8Bytes, WebSocket, WebSocketUpgrade}, ConnectInfo, Path, Query},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::any,
    Router,
};
use serde_json::{json, Value};
use std::{collections::{BTreeMap, HashMap, HashSet}, net::SocketAddr, sync::{LazyLock, Mutex}, time::Duration};
use tokio::sync::mpsc;
use crate::{config::ServerConfig, internal::{log, state}, status};
use super::{registry, rpc};

/// A registered client: the endpoints it listens to and the name it gave itself.
struct Connection { endpoints: Vec<String>, name: Option<String> }

/// TS `connectionEndpoints`: the registered clients by `ip:port`.
static CONNECTIONS: LazyLock<Mutex<BTreeMap<String, Connection>>> = LazyLock::new(Default::default);
/// `disconnect_connection` requests (the client id to drop) for the connection loops.
static DISCONNECTS: LazyLock<tokio::sync::broadcast::Sender<String>> = LazyLock::new(|| tokio::sync::broadcast::channel(16).0);

/// `resend_all` requests for the connection loops.
static RESEND: LazyLock<tokio::sync::broadcast::Sender<()>> = LazyLock::new(|| tokio::sync::broadcast::channel(4).0);

/// TS `WebsocketServer.sendUpdate()`: every client gets the current state of all its endpoints again (in full).
pub fn resend_all() { let _ = RESEND.send(()); }

/// The state a client gets when it starts listening to an endpoint: the snapshots, then the replays of one-shot data.
async fn send_initial(socket: &mut WebSocket, name: &str, sent: &mut HashMap<String, Value>) -> bool {
    forget(sent, name);
    for value in registry::get().snapshots_of(name) {
        if !send_state(socket, name, value, sent).await { return false; }
    }
    for value in registry::replays_of(name) {
        if !send_json(socket, registry::notification(name, value, false)).await { return false; }
    }
    true
}

/// Changes the client list and tells the panels who is connected (TS `notify_connection`). The names are a notify of
/// their own, so `notify_connection` keeps its format. Published under the lock: clients that register at the same
/// time must not leave the panels with the older list.
fn update_connections(change: impl FnOnce(&mut BTreeMap<String, Connection>)) {
    let mut connections = CONNECTIONS.lock().unwrap_or_else(|e| e.into_inner());
    change(&mut connections);
    let names: BTreeMap<&String, &String> = connections.iter().filter_map(|(client, connection)| Some((client, connection.name.as_ref()?))).collect();
    registry::notify("notify_connection_names", json!(names));
    let endpoints: BTreeMap<&String, &Vec<String>> = connections.iter().map(|(client, connection)| (client, &connection.endpoints)).collect();
    registry::notify("notify_connection", json!(endpoints));
}

const MAX_NAME_LENGTH: usize = 64;

/// The name a client gave itself, fit for the logs and the panel; it does not have to be unique.
fn connection_name(given: Option<&str>) -> Option<String> {
    let name: String = given?.chars().filter(|c| !c.is_control()).collect::<String>().trim().chars().take(MAX_NAME_LENGTH).collect();
    (!name.is_empty()).then_some(name)
}

/// TS `notify_disconnect`: the reason travels with a random id, then the socket closes.
async fn refuse(socket: &mut WebSocket, reason: &str) {
    tokio::time::sleep(Duration::from_millis(25)).await;
    let id = rand::random::<u32>() % 10_000;
    let _ = send_json(socket, json!({"jsonrpc": "2.0", "method": "notify_disconnect", "params": {"reason": reason}, "id": id})).await;
    let _ = socket.send(Message::Close(None)).await;
}

#[derive(serde::Deserialize)]
struct UpgradeOptions { dashboard: Option<bool>, name: Option<String> }

async fn upgrade(ws: WebSocketUpgrade, ConnectInfo(peer): ConnectInfo<SocketAddr>, Query(options): Query<UpgradeOptions>) -> Response {
    ws.on_upgrade(move |socket| handle_socket(socket, peer.to_string(), connection_name(options.name.as_deref()), options.dashboard == Some(true)))
}

async fn send_json(socket: &mut WebSocket, value: Value) -> bool {
    socket.send(Message::Text(value.to_string().into())).await.is_ok()
}

async fn send_state(socket: &mut WebSocket, method: &str, value: Value, sent: &mut HashMap<String, Value>) -> bool {
    let key = registry::state_key(method, &value);
    let (payload, partial) = if registry::is_per_target(method) {
        // The same state again changes nothing, but a bare toggle (no action) flips the element every time.
        let is_toggle = value.get("action").is_none() && value.get("state").is_none();
        if !is_toggle && sent.get(&key) == Some(&value) { return true; }
        (value.clone(), false)
    } else if let Some(previous) = sent.get(&key) {
        match registry::delta(previous, &value) { Some(d) => (d, true), None => return true }
    } else { (value.clone(), false) };
    let ok = send_json(socket, registry::notification(method, payload, partial)).await;
    if ok { sent.insert(key, value); }
    ok
}

/// Drops the sent baselines of a method (all of its connections for the named OBS states).
fn forget(sent: &mut HashMap<String, Value>, method: &str) {
    sent.retain(|key, _| key != method && !key.strip_prefix(method).is_some_and(|rest| rest.starts_with(':')));
}

/// Connection-specific endpoint allowlist and last successfully sent baseline.
async fn handle_socket(mut socket: WebSocket, client: String, name: Option<String>, dashboard: bool) {
    let label = name.as_ref().map_or_else(|| client.clone(), |name| format!("{client} ({name})"));
    if !(state::is_ready() || dashboard && state::dashboard_ready()) {
        log::debug(&format!("connection denied, backend not ready: {label}"));
        refuse(&mut socket, state::unready_message()).await;
        return;
    }
    log::notice(&format!("new client connected: {label}"));
    serve(&mut socket, &client, name, &label).await;
    log::debug(&format!("client disconnected: {label}"));
    update_connections(|connections| { connections.remove(&client); });
}

/// How long a request may hold up the next one of the same client. Quick requests keep their order (a slider sends
/// many), a slow one (an install, a model download) does not block the others.
const REQUEST_ORDER_LIMIT: Duration = Duration::from_secs(1);

/// Answers the requests of one client outside its connection loop, so the client keeps getting updates meanwhile.
/// Requests that were accepted run to the end even when the client disconnects.
async fn answer_requests(mut requests: mpsc::Receiver<Utf8Bytes>, replies: mpsc::Sender<Value>) {
    while let Some(text) = requests.recv().await {
        let replies = replies.clone();
        let request = tokio::spawn(async move {
            if let Some(reply) = rpc::handle_text_async(text.as_str()).await {
                // Fails only when the client is gone.
                let _ = replies.send(reply).await;
            }
        });
        let _ = tokio::time::timeout(REQUEST_ORDER_LIMIT, request).await;
    }
}

async fn serve(socket: &mut WebSocket, client: &str, name: Option<String>, label: &str) {
    let (request_sender, requests) = mpsc::channel(64);
    let (reply_sender, mut replies) = mpsc::channel(64);
    tokio::spawn(answer_requests(requests, reply_sender));
    let mut disconnects = DISCONNECTS.subscribe();
    let mut resends = RESEND.subscribe();
    // A client that does not register within a second is dropped.
    let registration_deadline = tokio::time::sleep(Duration::from_secs(1));
    tokio::pin!(registration_deadline);
    let mut registered = false;
    let mut updates = registry::get().subscribe();
    let mut endpoints = HashSet::<String>::new();
    let mut sent = HashMap::<String, Value>::new();
    if !send_json(socket, rpc::notification("status", status())).await { return; }
    loop {
        tokio::select! {
            packet = socket.recv() => match packet {
                Some(Ok(Message::Text(text))) => {
                    let incoming = serde_json::from_str::<Value>(text.as_str());
                    if let Ok(request) = &incoming
                        && let Some(method) = request.get("method").and_then(Value::as_str) {
                            if method == "disconnect_connection" {
                                let target = request.get("params").and_then(|params| params.get("client")).and_then(Value::as_str).unwrap_or_default().to_owned();
                                let _ = DISCONNECTS.send(target);
                                continue;
                            }
                            if matches!(method, "register_endpoints" | "unregister_endpoints") {
                                let id = request.get("id").cloned();
                                // Accept both legacy positional parameters and named JSON-RPC parameters:
                                //   params: ["notify_*", ...]
                                //   params: {"endpoints": ["notify_*", ...]}
                                let list = request.get("params").and_then(|params| match params {
                                    Value::Array(list) => Some(list),
                                    Value::Object(object) => object.get("endpoints").and_then(Value::as_array),
                                    _ => None,
                                });
                                let valid_request = request.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
                                    && id.as_ref().is_none_or(|id| id.is_null() || id.is_string() || id.is_number());
                                if !valid_request {
                                    if let Some(id) = id
                                        && !send_json(socket, rpc::error(id, -32600, "Invalid Request")).await { break; }
                                    continue;
                                }
                                let Some(names) = list.filter(|list| list.iter().all(Value::is_string) && (method == "unregister_endpoints" || !list.is_empty())) else {
                                    if method == "register_endpoints" {
                                        log::warn(&format!("client disconnected: {label} reason: invalid registration!"));
                                        refuse(socket, "array of endpoints required!").await;
                                        return;
                                    }
                                    if let Some(id) = id
                                        && !send_json(socket, rpc::error(id, -32602, "Invalid params")).await { break; }
                                    continue;
                                };
                                let known = registry::get().list();
                                let all = names.first().and_then(Value::as_str) == Some("all");
                                let requested: Vec<String> = if all { known.clone() } else { names.iter().filter_map(Value::as_str).map(str::to_owned).collect() };
                                let (names, invalid): (Vec<String>, Vec<String>) = requested.into_iter().partition(|name| known.contains(name));
                                if method == "register_endpoints" && !invalid.is_empty() {
                                    let id = rand::random::<u32>() % 10_000;
                                    if !send_json(socket, json!({"jsonrpc": "2.0", "method": "notify_warn", "params": {"reason": "invalid endpoints detected", "endpoints": invalid}, "id": id})).await { break; }
                                }
                                if method == "register_endpoints" {
                                    for name in &names {
                                        if endpoints.insert(name.clone()) && !send_initial(socket, name, &mut sent).await { return; }
                                    }
                                } else {
                                    for name in &names { endpoints.remove(name); forget(&mut sent, name); }
                                }
                                registered = registered || method == "register_endpoints";
                                if registered {
                                    let mut endpoints: Vec<String> = endpoints.iter().cloned().collect();
                                    endpoints.sort();
                                    let connection = Connection { endpoints, name: name.clone() };
                                    update_connections(|connections| { connections.insert(client.to_owned(), connection); });
                                }
                                if let Some(id) = id
                                    && !send_json(socket, rpc::success(id, json!({"endpoints": endpoints.iter().collect::<Vec<_>>() }))).await { break; }
                                continue;
                            }
                        }
                    if request_sender.send(text).await.is_err() { break; }
                }
                Some(Ok(Message::Binary(_))) => {
                    if !send_json(socket, rpc::error(Value::Null, -32700, "Parse error")).await { break; }
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {},
            },
            _ = &mut registration_deadline, if !registered => {
                log::warn(&format!("client disconnected: {label} reason: not registered in time!"));
                refuse(socket, "not registered in time!").await;
                return;
            }
            Some(reply) = replies.recv() => {
                if !send_json(socket, reply).await { break; }
            }
            target = disconnects.recv() => {
                if target.is_ok_and(|target| target == client) {
                    log::warn(&format!("client disconnected: {label} reason: disconnect message!"));
                    refuse(socket, "disconnect message!").await;
                    return;
                }
            }
            resend = resends.recv() => {
                if resend.is_err() && !matches!(resend, Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) { break; }
                let names: Vec<String> = endpoints.iter().cloned().collect();
                for name in names {
                    if !send_initial(socket, &name, &mut sent).await { return; }
                }
            }
            update = updates.recv() => match update {
                Ok(event) => {
                    if !endpoints.contains(&event.method) { continue; }
                    let delivered = if event.event {
                        send_json(socket, rpc::notification(&event.method, event.data)).await
                    } else {
                        send_state(socket, &event.method, event.data, &mut sent).await
                    };
                    if !delivered { break; }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    // Catch up from the authoritative full snapshots, not stale queued diffs.
                    for method in &endpoints {
                        for value in registry::get().snapshots_of(method) {
                            if !send_state(socket, method, value, &mut sent).await { return; }
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    }
    // Subscriptions and sent-state are dropped with this connection.
}

async fn upgrade_cava(ws: WebSocketUpgrade, Path(target): Path<String>) -> Response {
    let Some(subscription) = crate::cava::subscribe(target.trim().to_owned()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    ws.max_message_size(1024).on_upgrade(move |socket| serve_frames(socket, subscription))
}

/// The sound levels of a microphone. Only levels, never the sound itself.
async fn upgrade_microphone(ws: WebSocketUpgrade, Path(id): Path<String>) -> Response {
    let Some(subscription) = crate::webcam::meter::subscribe(id.trim()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    ws.max_message_size(1024).on_upgrade(move |socket| serve_frames(socket, subscription))
}

trait Frames: Send { fn next(&mut self) -> impl Future<Output = Option<Utf8Bytes>> + Send; }
impl Frames for crate::cava::Subscription { async fn next(&mut self) -> Option<Utf8Bytes> { Self::next(self).await } }
impl Frames for crate::webcam::meter::Subscription { async fn next(&mut self) -> Option<Utf8Bytes> { Self::next(self).await } }

/// These sockets only deliver the latest frame. They never enter the RPC registry.
async fn serve_frames(mut socket: WebSocket, mut subscription: impl Frames) {
    let period = Duration::from_secs(30);
    let mut heartbeat = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    let mut alive = true;
    loop {
        let message = tokio::select! {
            packet = socket.recv() => match packet {
                Some(Ok(Message::Pong(_))) => { alive = true; continue; }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => continue,
            },
            frame = subscription.next() => match frame {
                Some(frame) => Message::Text(frame),
                None => break,
            },
            _ = heartbeat.tick() => {
                if !alive { break; }
                alive = false;
                Message::Ping(Default::default())
            }
        };
        if !tokio::time::timeout(Duration::from_secs(2), socket.send(message)).await.is_ok_and(|result| result.is_ok()) {
            break;
        }
    }
}

fn router() -> Router {
    Router::new().route("/", any(upgrade)).route("/ws", any(upgrade))
        .route("/cava/{target}", any(upgrade_cava)).route("/cava/{target}/", any(upgrade_cava))
        .route("/ws/cava/{target}", any(upgrade_cava)).route("/ws/cava/{target}/", any(upgrade_cava))
        .route("/microphone/{id}", any(upgrade_microphone)).route("/ws/microphone/{id}", any(upgrade_microphone))
}

pub async fn run(config: ServerConfig) -> std::io::Result<()> {
    let app = router();
    let addr = SocketAddr::from(([0,0,0,0], config.wsport));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    log::success(&format!("JSON-RPC WebSocket server listening on ws://{addr}"));
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message as Wire;

    static SERVER_TEST: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn connect(path: &str) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router().into_make_service_with_connect_info::<SocketAddr>()).await });
        tokio_tungstenite::connect_async(format!("ws://{address}{path}")).await.unwrap().0
    }

    /// The next JSON message that is not the initial `status`.
    async fn next(socket: &mut (impl StreamExt<Item = Result<Wire, tokio_tungstenite::tungstenite::Error>> + Unpin)) -> Value {
        loop {
            let Some(Ok(Wire::Text(text))) = socket.next().await else { return Value::Null };
            let value: Value = serde_json::from_str(text.as_str()).unwrap();
            if value["method"] != "status" { return value; }
        }
    }

    #[tokio::test]
    async fn clients_that_do_not_register_are_dropped() {
        let _guard = SERVER_TEST.lock().await;
        state::set_ready(true);
        let mut socket = connect("/").await;
        let message = next(&mut socket).await;
        assert_eq!((message["method"].clone(), message["params"]["reason"].clone()), (json!("notify_disconnect"), json!("not registered in time!")));
    }

    #[tokio::test]
    async fn registration_needs_endpoints_and_reports_unknown_ones() {
        let _guard = SERVER_TEST.lock().await;
        state::set_ready(true);
        let mut empty = connect("/").await;
        empty.send(Wire::text(r#"{"jsonrpc":"2.0","method":"register_endpoints","params":[]}"#)).await.unwrap();
        assert_eq!(next(&mut empty).await["params"]["reason"], "array of endpoints required!");

        let mut socket = connect("/").await;
        socket.send(Wire::text(r#"{"jsonrpc":"2.0","method":"register_endpoints","params":["notify_timer","notify_connection","notify_bogus"],"id":1}"#)).await.unwrap();
        let warning = next(&mut socket).await;
        assert_eq!((warning["method"].clone(), warning["params"]["endpoints"].clone()), (json!("notify_warn"), json!(["notify_bogus"])));
        // Snapshots of the registered endpoints, the reply and the connection list arrive in any order.
        let (mut reply, mut connections) = (None, None);
        while reply.is_none() || connections.is_none() {
            let message = next(&mut socket).await;
            if message.get("result").is_some() { reply = Some(message); } else if message["method"] == "notify_connection" { connections = Some(message); }
        }
        assert_eq!(reply.unwrap()["result"]["endpoints"].as_array().map(|list| list.len()), Some(2));
        let connections = connections.unwrap();
        assert!(connections.get("params").is_some());
    }

    #[test]
    fn connection_names_are_optional_and_cleaned() {
        assert_eq!((connection_name(None), connection_name(Some(" \n "))), (None, None));
        assert_eq!(connection_name(Some(" overlay-screen\n")).as_deref(), Some("overlay-screen"));
        assert_eq!(connection_name(Some(&"ä".repeat(100))).map(|name| name.chars().count()), Some(MAX_NAME_LENGTH));
    }

    #[tokio::test]
    async fn a_named_client_is_listed_with_its_name_until_it_disconnects() {
        let _guard = SERVER_TEST.lock().await;
        state::set_ready(true);
        // The registry is global: only the entries of this test's names are compared.
        let named = |name: &str| registry::get().snapshot("notify_connection_names").and_then(|names| names.as_object()?.iter().find(|(_, value)| *value == name).map(|(client, _)| client.clone()));
        let register = r#"{"jsonrpc":"2.0","method":"register_endpoints","params":["notify_timer"],"id":1}"#;
        let mut socket = connect("/?name=overlay-test%20page").await;
        socket.send(Wire::text(register)).await.unwrap();
        loop { if next(&mut socket).await.get("result").is_some() { break; } }
        let client = named("overlay-test page").expect("the name is published");
        assert_eq!(registry::get().snapshot("notify_connection").unwrap()[&client], json!(["notify_timer"]));

        // Without a name only the endpoints are listed.
        let names_before = registry::get().snapshot("notify_connection_names").unwrap().as_object().unwrap().len();
        let mut unnamed = connect("/").await;
        unnamed.send(Wire::text(register)).await.unwrap();
        loop { if next(&mut unnamed).await.get("result").is_some() { break; } }
        assert_eq!(registry::get().snapshot("notify_connection_names").unwrap().as_object().unwrap().len(), names_before);

        socket.close(None).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async { while named("overlay-test page").is_some() { tokio::time::sleep(Duration::from_millis(5)).await; } }).await.expect("the name is removed");
        assert!(registry::get().snapshot("notify_connection").unwrap().get(&client).is_none());
    }

    #[tokio::test]
    async fn element_visibility_is_sent_in_full_for_every_element() {
        let _guard = SERVER_TEST.lock().await;
        state::set_ready(true);
        let mut socket = connect("/").await;
        socket.send(Wire::text(r#"{"jsonrpc":"2.0","method":"register_endpoints","params":["notify_toggle_element"],"id":1}"#)).await.unwrap();
        loop { if next(&mut socket).await.get("result").is_some() { break; } }
        let disable = |target: &str| json!({"target": target, "action": "disable"});
        let toggle = json!({"target": "full-b"});
        // The repeated disable of full-a is dropped, both toggles are delivered.
        for message in [disable("full-a"), disable("full-b"), disable("full-a"), toggle.clone(), toggle.clone(), disable("full-end")] { registry::notify("notify_toggle_element", message); }
        let mut received = Vec::new();
        while received.last() != Some(&disable("full-end")) {
            let message = next(&mut socket).await;
            assert!(!message.is_null(), "the connection closed early");
            // The registry is global: only our targets are compared.
            if message["params"]["target"].as_str().is_some_and(|target| target.starts_with("full-")) { assert!(message.get("partial").is_none()); received.push(message["params"].clone()); }
        }
        assert_eq!(received, [disable("full-a"), disable("full-b"), toggle.clone(), toggle, disable("full-end")]);
    }

    #[tokio::test]
    async fn a_slow_request_blocks_neither_updates_nor_later_requests() {
        use crate::{abstracts::api::FnApi, server::apis::register};
        static RELEASE: tokio::sync::Notify = tokio::sync::Notify::const_new();
        let _guard = SERVER_TEST.lock().await;
        state::set_ready(true);
        register(FnApi::post("test/slow", "test_slow", |_| async { RELEASE.notified().await; json!({"slow": true}) })).unwrap();
        register(FnApi::post("test/quick", "test_quick", |_| async { json!({"quick": true}) })).unwrap();
        let mut socket = connect("/").await;
        socket.send(Wire::text(r#"{"jsonrpc":"2.0","method":"register_endpoints","params":["notify_timer"],"id":1}"#)).await.unwrap();
        loop { if next(&mut socket).await.get("result").is_some() { break; } }

        socket.send(Wire::text(r#"{"jsonrpc":"2.0","method":"test_slow","params":{},"id":2}"#)).await.unwrap();
        socket.send(Wire::text(r#"{"jsonrpc":"2.0","method":"test_quick","params":{},"id":3}"#)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let marker = json!({"slow_request_test": uuid::Uuid::new_v4().to_string()});
        registry::notify("notify_timer", marker.clone());
        let (mut updated, mut answered) = (false, false);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !(updated && answered) {
                let message = next(&mut socket).await;
                assert!(!message.is_null(), "the connection closed early");
                assert_ne!(message["id"], 2, "the slow request is still running");
                updated |= message["params"]["slow_request_test"] == marker["slow_request_test"];
                answered |= message["id"] == 3;
            }
        }).await.expect("the slow request blocks the connection");

        RELEASE.notify_one();
        let slow = tokio::time::timeout(Duration::from_secs(5), async { loop { let message = next(&mut socket).await; if message["id"] == 2 { break message; } } }).await.unwrap();
        assert_eq!(slow["method"], "result_test_slow");
    }

    #[tokio::test]
    async fn resend_all_gives_every_client_the_current_state_again() {
        let _guard = SERVER_TEST.lock().await;
        state::set_ready(true);
        let mut socket = connect("/").await;
        socket.send(Wire::text(r#"{"jsonrpc":"2.0","method":"register_endpoints","params":["notify_test_mode"],"id":1}"#)).await.unwrap();
        loop { if next(&mut socket).await.get("result").is_some() { break; } }
        registry::notify("notify_test_mode", json!({"active": true}));
        let first = loop { let message = next(&mut socket).await; if message["method"] == "notify_test_mode" { break message; } };
        assert_eq!(first["params"]["active"], json!(true));
        // The same state is not sent twice by itself ...
        registry::notify("notify_test_mode", json!({"active": true}));
        resend_all();
        // ... but a resend sends it in full.
        let again = loop { let message = next(&mut socket).await; if message["method"] == "notify_test_mode" { break message; } };
        assert_eq!(again["params"]["active"], json!(true));
        registry::notify("notify_test_mode", json!({"active": false}));
    }

    #[tokio::test]
    async fn dashboard_connects_before_full_startup_and_receives_component_updates() {
        let _guard = SERVER_TEST.lock().await;
        state::set_ready(false);
        state::set_dashboard_ready(true);
        state::loading("dashboard_startup_test");

        let mut legacy = connect("/").await;
        assert_eq!(next(&mut legacy).await["params"]["reason"], state::unready_message());

        let mut dashboard = connect("/?dashboard=true").await;
        let Some(Ok(Wire::Text(text))) = dashboard.next().await else { panic!("missing dashboard status") };
        let status: Value = serde_json::from_str(text.as_str()).unwrap();
        assert_eq!(status["params"]["ready"], false);
        assert_eq!(status["params"]["dashboard_ready"], true);
        dashboard.send(Wire::text(r#"{"jsonrpc":"2.0","method":"register_endpoints","params":["notify_startup_update"],"id":1}"#)).await.unwrap();

        async fn expect_component(socket: &mut (impl StreamExt<Item = Result<Wire, tokio_tungstenite::tungstenite::Error>> + Unpin), expected: &str) {
            loop {
                let message = next(socket).await;
                assert!(!message.is_null(), "socket closed before the component update");
                if message["method"] == "notify_startup_update" && message["params"].as_array().unwrap().iter()
                    .any(|component| component["id"] == "dashboard_startup_test" && component["state"] == expected) { break; }
            }
        }

        expect_component(&mut dashboard, "loading").await;
        state::loaded("dashboard_startup_test");
        tokio::time::timeout(Duration::from_secs(2), expect_component(&mut dashboard, "ready")).await.unwrap();
        state::set_dashboard_ready(false);
    }
}
