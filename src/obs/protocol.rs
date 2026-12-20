//! obs-websocket v5 client for one connection. The protocol is spoken directly (instead of through
//! a typed crate) so requests and replies pass through exactly like in TS `obs-websocket-js`,
//! including the canvas fields of newer OBS versions.
use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::{Arc, Mutex}, time::Duration};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

/// `EventSubscription.All`: everything but the high-volume events (obs-websocket-js default).
const EVENT_SUBSCRIPTIONS: u64 = 2047;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct ObsError { pub code: i64, pub message: String }
impl std::fmt::Display for ObsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "{} ({})", self.message, self.code) }
}
impl std::error::Error for ObsError {}
fn error(code: i64, message: impl Into<String>) -> ObsError { ObsError { code, message: message.into() } }

/// What an open connection reports.
#[derive(Debug)]
pub enum Incoming {
    Event { kind: String, data: Value },
    /// The socket is gone (`ConnectionClosed` / `ConnectionError` in obs-websocket-js).
    Closed(ObsError),
}

type Pending = Arc<Mutex<HashMap<String, oneshot::Sender<Result<Value, ObsError>>>>>;

pub struct ObsSocket {
    outgoing: mpsc::UnboundedSender<Message>,
    pending: Pending,
}

/// The `authentication` string of the Identify message.
pub fn authentication(password: &str, salt: &str, challenge: &str) -> String {
    let hash = |text: String| STANDARD.encode(Sha256::digest(text.as_bytes()));
    let secret = hash(format!("{password}{salt}"));
    hash(format!("{secret}{challenge}"))
}

fn parse(message: Message) -> Option<Value> {
    match message {
        Message::Text(text) => serde_json::from_str(text.as_str()).ok(),
        Message::Binary(bytes) => serde_json::from_slice(&bytes).ok(),
        _ => None,
    }
}

impl ObsSocket {
    pub async fn connect(ip: &str, port: u16, password: &str) -> Result<(Self, mpsc::UnboundedReceiver<Incoming>), ObsError> {
        let (stream, _) = tokio_tungstenite::connect_async(format!("ws://{ip}:{port}")).await.map_err(|e| error(-1, e.to_string()))?;
        let (mut sink, mut source) = stream.split();
        let mut next = async || -> Result<Value, ObsError> {
            loop {
                match source.next().await {
                    Some(Ok(Message::Close(frame))) => return Err(error(frame.map_or(1005, |f| u16::from(f.code) as i64), "closed during handshake")),
                    Some(Ok(message)) => if let Some(value) = parse(message) { return Ok(value) },
                    Some(Err(e)) => return Err(error(-1, e.to_string())),
                    None => return Err(error(1006, "closed during handshake")),
                }
            }
        };
        let hello = next().await?;
        let mut identify = json!({"rpcVersion": 1, "eventSubscriptions": EVENT_SUBSCRIPTIONS});
        if let Some(auth) = hello["d"].get("authentication") {
            let (salt, challenge) = (auth["salt"].as_str().unwrap_or(""), auth["challenge"].as_str().unwrap_or(""));
            identify["authentication"] = Value::String(authentication(password, salt, challenge));
        }
        sink.send(Message::text(json!({"op": 1, "d": identify}).to_string())).await.map_err(|e| error(-1, e.to_string()))?;
        loop {
            let message = next().await?;
            if message["op"] == 2 { break; }
        }

        let (outgoing, mut outgoing_rx) = mpsc::unbounded_channel::<Message>();
        let (incoming_tx, incoming) = mpsc::unbounded_channel();
        let pending: Pending = Default::default();
        let reader_pending = pending.clone();
        crate::internal::runtime::spawn(async move {
            let closed = loop {
                tokio::select! {
                    message = source.next() => match message {
                        Some(Ok(Message::Close(frame))) => break error(frame.as_ref().map_or(1005, |f| u16::from(f.code) as i64), frame.map(|f| f.reason.to_string()).unwrap_or_default()),
                        Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
                        Some(Ok(message)) => {
                            let Some(value) = parse(message) else { continue };
                            match value["op"].as_i64() {
                                Some(5) => { let _ = incoming_tx.send(Incoming::Event { kind: value["d"]["eventType"].as_str().unwrap_or("").to_owned(), data: value["d"].get("eventData").cloned().unwrap_or(Value::Null) }); }
                                Some(7) => {
                                    let data = &value["d"];
                                    let id = data["requestId"].as_str().unwrap_or("");
                                    let Some(reply) = reader_pending.lock().unwrap().remove(id) else { continue };
                                    let status = &data["requestStatus"];
                                    let _ = reply.send(if status["result"] == true {
                                        Ok(data.get("responseData").cloned().unwrap_or(Value::Null))
                                    } else {
                                        Err(error(status["code"].as_i64().unwrap_or(-1), status["comment"].as_str().unwrap_or("request failed")))
                                    });
                                }
                                _ => {}
                            }
                        }
                        Some(Err(e)) => break error(-1, e.to_string()),
                        None => break error(1006, "connection lost"),
                    },
                    Some(message) = outgoing_rx.recv() => { if sink.send(message).await.is_err() { break error(1006, "connection lost"); } }
                }
            };
            let _ = sink.close().await;
            for (_, reply) in reader_pending.lock().unwrap().drain() { let _ = reply.send(Err(closed.clone())); }
            let _ = incoming_tx.send(Incoming::Closed(closed));
        });
        Ok((Self { outgoing, pending }, incoming))
    }

    pub async fn call(&self, request_type: &str, data: Option<Value>) -> Result<Value, ObsError> {
        let id = uuid::Uuid::new_v4().to_string();
        let (reply, answer) = oneshot::channel();
        self.pending.lock().unwrap().insert(id.clone(), reply);
        let mut request = json!({"requestType": request_type, "requestId": id});
        if let Some(data) = data.filter(|data| !data.is_null()) { request["requestData"] = data; }
        if self.outgoing.send(Message::text(json!({"op": 6, "d": request}).to_string())).is_err() {
            self.pending.lock().unwrap().remove(&id);
            return Err(error(1006, "not connected"));
        }
        match tokio::time::timeout(REQUEST_TIMEOUT, answer).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(error(1006, "connection lost")),
            Err(_) => { self.pending.lock().unwrap().remove(&id); Err(error(-1, format!("request {request_type} timed out"))) }
        }
    }

    /// Closes the socket; the reader reports it as `Incoming::Closed`.
    pub fn close(&self) { let _ = self.outgoing.send(Message::Close(None)); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn authentication_matches_the_specification() {
        // Computed independently with hashlib: base64(sha256(base64(sha256(password+salt))+challenge)).
        assert_eq!(authentication("supersecretpassword", "lM1GncleQOaCu9lT1yeUZhFYnqhsLLP1G5lAGo3ixaI=", "+IxH4CnCiqpX1rM9scsNynZzbOe4KhTi5qGOykwhjbU="),
            "GIQcFkANUWIAmzJL8PJyxbIJ/8vMfOHIuZ2gp9CRdro=");
    }

    /// A tiny OBS: asks for authentication, answers one request, fails another, sends an event.
    async fn fake_obs(listener: TcpListener) {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        let hello = json!({"op": 0, "d": {"obsWebSocketVersion": "5.5.0", "rpcVersion": 1, "authentication": {"challenge": "+IxH4CnCiqpX1rM9scsNynZzbOe4KhTi5qGOykwhjbU=", "salt": "lM1GncleQOaCu9lT1yeUZhFYnqhsLLP1G5lAGo3ixaI="}}});
        socket.send(Message::text(hello.to_string())).await.unwrap();
        let identify = parse(socket.next().await.unwrap().unwrap()).unwrap();
        assert_eq!(identify["d"]["authentication"], "GIQcFkANUWIAmzJL8PJyxbIJ/8vMfOHIuZ2gp9CRdro=");
        assert_eq!(identify["d"]["eventSubscriptions"], 2047);
        socket.send(Message::text(json!({"op": 2, "d": {"negotiatedRpcVersion": 1}}).to_string())).await.unwrap();
        while let Some(Ok(message)) = socket.next().await {
            let Some(request) = parse(message) else { break };
            let d = &request["d"];
            let reply = match d["requestType"].as_str().unwrap() {
                "GetVersion" => json!({"requestStatus": {"result": true, "code": 100}, "responseData": {"echo": d["requestData"]}}),
                _ => json!({"requestStatus": {"result": false, "code": 600, "comment": "No source was found"}}),
            };
            let mut reply_data = json!({"requestType": d["requestType"], "requestId": d["requestId"]});
            reply_data.as_object_mut().unwrap().extend(reply.as_object().unwrap().clone());
            socket.send(Message::text(json!({"op": 7, "d": reply_data}).to_string())).await.unwrap();
            if d["requestType"] == "GetVersion" {
                socket.send(Message::text(json!({"op": 5, "d": {"eventType": "CurrentProgramSceneChanged", "eventIntent": 4, "eventData": {"sceneName": "Main"}}}).to_string())).await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn handshake_requests_events_and_close() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(fake_obs(listener));
        let (socket, mut incoming) = ObsSocket::connect("127.0.0.1", port, "supersecretpassword").await.unwrap();
        assert_eq!(socket.call("GetVersion", Some(json!({"a": 1}))).await.unwrap(), json!({"echo": {"a": 1}}));
        let missing = socket.call("GetInputSettings", None).await.unwrap_err();
        assert_eq!((missing.code, missing.message.as_str()), (600, "No source was found"));
        match incoming.recv().await.unwrap() {
            Incoming::Event { kind, data } => assert_eq!((kind.as_str(), data), ("CurrentProgramSceneChanged", json!({"sceneName": "Main"}))),
            other => panic!("{other:?}"),
        }
        socket.close();
        assert!(matches!(incoming.recv().await, Some(Incoming::Closed(_))));
        assert!(socket.call("GetVersion", None).await.is_err(), "calls after the close fail");
    }

    #[tokio::test]
    async fn a_wrong_password_is_an_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            socket.send(Message::text(json!({"op": 0, "d": {"rpcVersion": 1}}).to_string())).await.unwrap();
            socket.next().await;
            socket.close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame { code: 4009.into(), reason: "Authentication failed.".into() })).await.unwrap();
        });
        let error = ObsSocket::connect("127.0.0.1", port, "wrong").await.err().unwrap();
        assert_eq!(error.code, 4009);
    }
}
