//! Twitch EventSub over WebSocket.
//!
//! The TS backend delegated this to Twurple's `EventSubWsListener` (in a worker
//! thread). This speaks the documented protocol directly: connect, wait for
//! `session_welcome`, create the subscriptions with that session id, then
//! forward `notification`s. `session_reconnect`, keepalive timeouts, duplicate
//! messages and revocations are handled here; callers only see `Notification`s.
use super::client::TwitchClient;
use crate::internal::log;
use anyhow::{bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{collections::{HashSet, VecDeque}, sync::atomic::{AtomicBool, AtomicUsize, Ordering}, time::Duration};
use tokio::{net::TcpStream, sync::mpsc, time::timeout};
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};

const DEFAULT_URL: &str = "wss://eventsub.wss.twitch.tv/ws?keepalive_timeout_seconds=30";
/// Twitch asks clients to allow a little time beyond the announced keepalive.
const KEEPALIVE_GRACE: Duration = Duration::from_secs(10);
const WELCOME_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// How long the replaced socket may stay silent before it is considered drained.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(3);
const DEDUP_WINDOW: usize = 512;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Debug, Clone, PartialEq)]
pub struct Subscription {
    pub kind: &'static str,
    pub version: &'static str,
    pub condition: Value,
}

/// A delivered event. `event` is Twitch's raw snake_case payload.
#[derive(Debug, Clone, PartialEq)]
pub struct Notification {
    pub kind: String,
    pub event: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    Welcome { session_id: String, keepalive: Duration },
    Keepalive,
    Notification(Notification),
    Reconnect { url: String },
    Revocation { kind: String, status: String },
    /// Unknown message types are ignored, as the protocol requires.
    Other,
}

/// Parses one text frame into `(message_id, frame)`.
pub fn parse_frame(text: &str) -> Result<(String, Frame)> {
    let message: Value = serde_json::from_str(text).context("EventSub frame is not JSON")?;
    let metadata = &message["metadata"];
    let message_id = metadata["message_id"].as_str().unwrap_or_default().to_owned();
    let payload = &message["payload"];
    let frame = match metadata["message_type"].as_str().unwrap_or_default() {
        "session_welcome" => Frame::Welcome {
            session_id: payload["session"]["id"].as_str().context("welcome without session id")?.to_owned(),
            keepalive: Duration::from_secs(payload["session"]["keepalive_timeout_seconds"].as_u64().unwrap_or(10)),
        },
        "session_keepalive" => Frame::Keepalive,
        "notification" => Frame::Notification(Notification {
            kind: payload["subscription"]["type"].as_str().unwrap_or_default().to_owned(),
            event: payload["event"].clone(),
        }),
        "session_reconnect" => Frame::Reconnect {
            url: payload["session"]["reconnect_url"].as_str().context("reconnect without url")?.to_owned(),
        },
        "revocation" => Frame::Revocation {
            kind: payload["subscription"]["type"].as_str().unwrap_or_default().to_owned(),
            status: payload["subscription"]["status"].as_str().unwrap_or_default().to_owned(),
        },
        _ => Frame::Other,
    };
    Ok((message_id, frame))
}

/// Twitch may deliver a message twice (especially around reconnects). Remembers
/// the most recent ids; `first_time` is false for a repeat.
#[derive(Default)]
pub struct Dedup { seen: HashSet<String>, order: VecDeque<String> }

impl Dedup {
    pub fn first_time(&mut self, message_id: &str) -> bool {
        if message_id.is_empty() { return true; }
        if !self.seen.insert(message_id.to_owned()) { return false; }
        self.order.push_back(message_id.to_owned());
        if self.order.len() > DEDUP_WINDOW {
            if let Some(oldest) = self.order.pop_front() { self.seen.remove(&oldest); }
        }
        true
    }
}

async fn connect(url: &str) -> Result<Socket> {
    let (socket, _) = connect_async(url).await.with_context(|| format!("EventSub connect to {url} failed"))?;
    Ok(socket)
}

/// Reads until the next frame, answering pings. `None` when the socket closed.
async fn next_frame(socket: &mut Socket, limit: Duration) -> Result<Option<(String, Frame)>> {
    loop {
        let message = match timeout(limit, socket.next()).await {
            Err(_) => bail!("no EventSub message within {}s", limit.as_secs()),
            Ok(None) => return Ok(None),
            Ok(Some(message)) => message?,
        };
        match message {
            Message::Text(text) => return parse_frame(text.as_str()).map(Some),
            Message::Ping(payload) => socket.send(Message::Pong(payload)).await?,
            Message::Close(_) => return Ok(None),
            _ => {}
        }
    }
}

/// What the diagnostics API reports (TS `getEventSubDiagnostics`).
static ACTIVE: AtomicBool = AtomicBool::new(false);
static CONNECTED: AtomicBool = AtomicBool::new(false);
static SUBSCRIPTIONS: AtomicUsize = AtomicUsize::new(0);

/// Marks the listener active while `run` is alive.
struct ActiveGuard;
impl ActiveGuard {
    fn new() -> Self { ACTIVE.store(true, Ordering::Relaxed); Self }
}
impl Drop for ActiveGuard {
    fn drop(&mut self) {
        ACTIVE.store(false, Ordering::Relaxed);
        CONNECTED.store(false, Ordering::Relaxed);
        SUBSCRIPTIONS.store(0, Ordering::Relaxed);
    }
}

/// The diagnostics of the one EventSub socket. TS had a socket per authorised user; everything here
/// runs on the control account.
pub fn status(client: Option<&TwitchClient>) -> Value {
    let (active, connected, subscriptions) = (ACTIVE.load(Ordering::Relaxed), CONNECTED.load(Ordering::Relaxed), SUBSCRIPTIONS.load(Ordering::Relaxed));
    let Some(client) = client.filter(|_| active) else {
        return json!({"listener_active": false, "websocket_connections": 0, "subscriptions": 0, "auth_users": [], "sockets": []});
    };
    json!({
        "listener_active": true,
        "websocket_connections": u8::from(connected),
        "subscriptions": subscriptions,
        "auth_users": if subscriptions > 0 { json!([client.control_user_id]) } else { json!([]) },
        "sockets": if connected { json!([{"user_id": client.control_user_id, "connected": true, "ready_to_subscribe": true, "subscriptions": subscriptions}]) } else { json!([]) },
    })
}

async fn subscribe_all(client: &TwitchClient, session_id: &str, subscriptions: &[Subscription]) {
    let mut created = 0;
    for subscription in subscriptions {
        match client.create_eventsub_subscription(subscription, session_id).await {
            Ok(()) => created += 1,
            Err(error) => log::warn(&format!("EventSub subscription {} failed: {error:#}", subscription.kind)),
        }
    }
    SUBSCRIPTIONS.store(created, Ordering::Relaxed);
    let summary = format!("EventSub subscribed {created}/{} events", subscriptions.len());
    if created == subscriptions.len() { log::success(&summary) } else { log::warn(&summary) }
}

/// Forwards what is still arriving on a socket that is being replaced, until it closes.
async fn drain(socket: &mut Socket, events: &mpsc::UnboundedSender<Notification>, dedup: &mut Dedup) {
    while let Ok(Some((message_id, frame))) = next_frame(socket, DRAIN_TIMEOUT).await {
        if let Frame::Notification(notification) = frame {
            if dedup.first_time(&message_id) { let _ = events.send(notification); }
        }
    }
    let _ = socket.close(None).await;
}

/// One socket until it ends. A `session_reconnect` first connects the new socket
/// and waits for its welcome (its subscriptions carry over), then swaps.
async fn session<S, F>(
    subscribe: &S, url: &str, events: &mpsc::UnboundedSender<Notification>, dedup: &mut Dedup,
    welcomed: &mut bool,
) -> Result<()>
where S: Fn(String) -> F, F: std::future::Future<Output = ()> {
    let mut socket = connect(url).await?;
    let mut fresh = true;
    let mut keepalive = WELCOME_TIMEOUT;
    loop {
        let Some((message_id, frame)) = next_frame(&mut socket, keepalive).await? else { return Ok(()) };
        if !dedup.first_time(&message_id) { continue; }
        match frame {
            Frame::Welcome { session_id, keepalive: announced } => {
                keepalive = announced + KEEPALIVE_GRACE;
                *welcomed = true;
                CONNECTED.store(true, Ordering::Relaxed);
                log::info(&format!("EventSub session {session_id} ready"));
                if fresh { subscribe(session_id).await; }
            }
            Frame::Keepalive | Frame::Other => {}
            Frame::Notification(notification) => {
                if events.send(notification).is_err() { return Ok(()); }
            }
            Frame::Reconnect { url } => {
                log::notice("EventSub asked to reconnect");
                let mut next = connect(&url).await?;
                match next_frame(&mut next, WELCOME_TIMEOUT).await? {
                    Some((id, Frame::Welcome { keepalive: announced, .. })) => {
                        dedup.first_time(&id);
                        keepalive = announced + KEEPALIVE_GRACE;
                    }
                    _ => bail!("reconnect socket did not send a welcome"),
                }
                // Twitch keeps delivering on the old socket until the new one has welcomed:
                // read it dry before dropping it so nothing in flight is lost.
                drain(&mut socket, events, dedup).await;
                socket = next;
                fresh = false;
            }
            Frame::Revocation { kind, status } => {
                log::warn(&format!("EventSub subscription {kind} was revoked ({status})"));
            }
        }
    }
}

/// Keeps one EventSub session alive forever: reconnects with backoff after
/// failures. Run it on the Twitch runtime and drop the future to stop it.
pub async fn run(client: &TwitchClient, subscriptions: Vec<Subscription>, events: mpsc::UnboundedSender<Notification>) {
    let _active = ActiveGuard::new();
    let subscriptions = &subscriptions;
    let subscribe = |session_id: String| async move { subscribe_all(client, &session_id, subscriptions).await };
    let mut dedup = Dedup::default();
    let mut backoff = Duration::from_secs(1);
    loop {
        let mut welcomed = false;
        let result = session(&subscribe, DEFAULT_URL, &events, &mut dedup, &mut welcomed).await;
        CONNECTED.store(false, Ordering::Relaxed);
        // A session that got going was healthy: its failure starts a fresh backoff.
        if welcomed { backoff = Duration::from_secs(1); }
        match result {
            Ok(()) if events.is_closed() => return,
            Ok(()) => log::warn("EventSub socket closed"),
            Err(error) => log::warn(&format!("EventSub session failed: {error:#}")),
        }
        log::info(&format!("EventSub reconnecting in {}s", backoff.as_secs()));
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn frame(kind: &str, payload: Value) -> String {
        json!({"metadata": {"message_id": "m1", "message_type": kind, "message_timestamp": "2026-12-20T10:00:00Z"}, "payload": payload}).to_string()
    }

    #[test]
    fn welcome_carries_session_and_keepalive() {
        let text = frame("session_welcome", json!({"session": {"id": "AQo", "status": "connected", "keepalive_timeout_seconds": 30, "reconnect_url": null}}));
        assert_eq!(parse_frame(&text).unwrap(), ("m1".into(), Frame::Welcome { session_id: "AQo".into(), keepalive: Duration::from_secs(30) }));
    }

    #[test]
    fn notification_exposes_type_and_event() {
        let text = frame("notification", json!({"subscription": {"id": "s", "type": "channel.follow", "version": "2"}, "event": {"user_id": "1"}}));
        let (_, Frame::Notification(notification)) = parse_frame(&text).unwrap() else { panic!("not a notification") };
        assert_eq!((notification.kind.as_str(), &notification.event["user_id"]), ("channel.follow", &json!("1")));
    }

    #[test]
    fn reconnect_revocation_keepalive_and_unknown() {
        let reconnect = frame("session_reconnect", json!({"session": {"id": "x", "reconnect_url": "wss://next"}}));
        assert_eq!(parse_frame(&reconnect).unwrap().1, Frame::Reconnect { url: "wss://next".into() });
        let revoked = frame("revocation", json!({"subscription": {"type": "channel.follow", "status": "authorization_revoked"}}));
        assert_eq!(parse_frame(&revoked).unwrap().1, Frame::Revocation { kind: "channel.follow".into(), status: "authorization_revoked".into() });
        assert_eq!(parse_frame(&frame("session_keepalive", json!({}))).unwrap().1, Frame::Keepalive);
        assert_eq!(parse_frame(&frame("something_new", json!({}))).unwrap().1, Frame::Other);
        assert!(parse_frame("not json").is_err());
        assert!(parse_frame(&frame("session_welcome", json!({}))).is_err());
    }

    #[test]
    fn dedup_drops_repeats_and_forgets_old_ids() {
        let mut dedup = Dedup::default();
        assert!(dedup.first_time("a"));
        assert!(!dedup.first_time("a"));
        assert!(dedup.first_time(""), "frames without an id are never dropped");
        for index in 0..DEDUP_WINDOW { dedup.first_time(&format!("id{index}")); }
        assert!(dedup.first_time("a"), "the oldest id left the window");
    }

    async fn send(socket: &mut WebSocketStream<TcpStream>, id: &str, kind: &str, payload: Value) {
        let text = json!({"metadata": {"message_id": id, "message_type": kind}, "payload": payload}).to_string();
        socket.send(Message::text(text)).await.unwrap();
    }

    /// Mock EventSub server: first connection welcomes, delivers n1, asks to reconnect to
    /// this same server; the second connection welcomes, delivers n2 twice (same message
    /// id) and closes.
    #[tokio::test]
    async fn reconnect_keeps_subscriptions_and_drops_duplicates() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let reconnect_url = url.clone();
        let server = tokio::spawn(async move {
            let welcome = |id: &str| json!({"session": {"id": id, "keepalive_timeout_seconds": 30}});
            let note = |tag: &str| json!({"subscription": {"type": "channel.follow"}, "event": {"tag": tag}});

            let mut first = tokio_tungstenite::accept_async(listener.accept().await.unwrap().0).await.unwrap();
            send(&mut first, "w1", "session_welcome", welcome("A")).await;
            send(&mut first, "n1", "notification", note("one")).await;
            send(&mut first, "r1", "session_reconnect", json!({"session": {"id": "A", "reconnect_url": reconnect_url}})).await;
            send(&mut first, "n1b", "notification", note("one-b")).await; // still in flight on the old socket
            send(&mut first, "n1", "notification", note("one")).await; // a repeat

            let mut second = tokio_tungstenite::accept_async(listener.accept().await.unwrap().0).await.unwrap();
            send(&mut second, "w2", "session_welcome", welcome("B")).await;
            send(&mut second, "n2", "notification", note("two")).await;
            send(&mut second, "n2", "notification", note("two")).await;
            let _ = second.close(None).await;
        });

        let subscribed = std::sync::Mutex::new(Vec::new());
        let subscribe = |session_id: String| { subscribed.lock().unwrap().push(session_id); async {} };
        let (events, mut received) = mpsc::unbounded_channel();
        let mut dedup = Dedup::default();
        session(&subscribe, &url, &events, &mut dedup, &mut false).await.unwrap();
        server.await.unwrap();

        let mut tags = Vec::new();
        while let Ok(notification) = received.try_recv() { tags.push(notification.event["tag"].as_str().unwrap().to_owned()); }
        assert_eq!(tags, ["one", "one-b", "two"], "the repeated message id is delivered once");
        assert_eq!(*subscribed.lock().unwrap(), ["A"], "subscriptions carry over a reconnect; only the first session subscribes");
    }

    #[tokio::test]
    async fn silent_socket_times_out_instead_of_hanging() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let socket = tokio_tungstenite::accept_async(listener.accept().await.unwrap().0).await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
            drop(socket);
        });
        let mut client_socket = connect(&url).await.unwrap();
        let error = next_frame(&mut client_socket, Duration::from_millis(100)).await.unwrap_err();
        assert!(error.to_string().contains("no EventSub message"));
        server.abort();
    }
}
