//! A scripted OBS for tests: answers requests from a closure and sends the events it is given.
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::{net::TcpListener, sync::mpsc};
use tokio_tungstenite::tungstenite::Message;

pub type Answer = Box<dyn Fn(&str, &Value) -> Result<Value, (i64, String)> + Send + Sync>;

/// Listens on a free port; returns the port and a sender for events (`eventType`, `eventData`).
pub async fn start(answer: Answer) -> (u16, mpsc::UnboundedSender<(String, Value)>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (events, mut events_rx) = mpsc::unbounded_channel::<(String, Value)>();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        socket.send(Message::text(json!({"op": 0, "d": {"obsWebSocketVersion": "5.6.0", "rpcVersion": 1}}).to_string())).await.unwrap();
        socket.next().await;
        socket.send(Message::text(json!({"op": 2, "d": {"negotiatedRpcVersion": 1}}).to_string())).await.unwrap();
        loop {
            tokio::select! {
                message = socket.next() => {
                    let Some(Ok(Message::Text(text))) = message else { break };
                    let request: Value = serde_json::from_str(text.as_str()).unwrap();
                    let d = &request["d"];
                    let kind = d["requestType"].as_str().unwrap();
                    let status = match answer(kind, d.get("requestData").unwrap_or(&Value::Null)) {
                        Ok(data) => json!({"requestStatus": {"result": true, "code": 100}, "responseData": data}),
                        Err((code, comment)) => json!({"requestStatus": {"result": false, "code": code, "comment": comment}}),
                    };
                    let mut reply = json!({"requestType": kind, "requestId": d["requestId"]});
                    reply.as_object_mut().unwrap().extend(status.as_object().unwrap().clone());
                    socket.send(Message::text(json!({"op": 7, "d": reply}).to_string())).await.unwrap();
                }
                Some((kind, data)) = events_rx.recv() => {
                    socket.send(Message::text(json!({"op": 5, "d": {"eventType": kind, "eventIntent": 1, "eventData": data}}).to_string())).await.unwrap();
                }
            }
        }
    });
    (port, events)
}
