//! The connections the panel shows in its header (TS ConnectionHelper): `twitch` and `cloud`.
//! `notify_connection_update`: `{twitch: {...}, cloud: {...}}`.
use crate::server::registry;
use serde_json::{json, Map, Value};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::Duration;

static CONNECTIONS: LazyLock<Mutex<Map<String, Value>>> = LazyLock::new(|| {
    let now = now_ms();
    Mutex::new(["twitch", "cloud"].iter().map(|name| ((*name).to_owned(), json!({"name": name, "state": "disconnected", "enabled": false, "connected": false, "updatedAt": now}))).collect())
});

fn connections() -> MutexGuard<'static, Map<String, Value>> { CONNECTIONS.lock().unwrap_or_else(|e| e.into_inner()) }

fn now_ms() -> i64 { chrono::Utc::now().timestamp_millis() }

/// TS `getManagedConnections`.
pub fn all() -> Value { Value::Object(connections().clone()) }

/// TS `setManagedConnection`: merges `data` into the connection and tells the panels. `connected`
/// defaults to `state == "connected"`.
pub fn set(name: &str, data: Value) {
    {
        let mut connections = connections();
        let mut current = connections.get(name).cloned().unwrap_or_else(|| json!({"name": name}));
        let connected = data.get("connected").and_then(Value::as_bool).unwrap_or(data["state"] == "connected");
        if let (Some(target), Some(source)) = (current.as_object_mut(), data.as_object()) {
            for (key, value) in source { target.insert(key.clone(), value.clone()); }
            target.insert("name".into(), json!(name));
            target.insert("connected".into(), json!(connected));
            target.insert("updatedAt".into(), json!(now_ms()));
        }
        connections.insert(name.to_owned(), current);
        registry::notify("notify_connection_update", Value::Object(connections.clone()));
    }
}

/// Waits for the initial connection attempt. Authorization can be completed later.
pub async fn wait_ready(name: &str, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        {
            let connections = connections();
            if let Some(connection) = connections.get(name) {
                match connection["state"].as_str() {
                    Some("connected" | "auth_required") => return true,
                    Some("error") => return false,
                    Some("disconnected") if connection["enabled"] == true => return false,
                    _ => {}
                }
            }
        }
        let now = tokio::time::Instant::now();
        if now >= deadline { return false; }
        tokio::time::sleep_until(deadline.min(now + Duration::from_millis(50))).await;
    }
}

/// The panels get the (still disconnected) states right away.
pub fn init() { registry::notify("notify_connection_update", all()); }

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn waiting_ends_when_the_connection_settles_or_the_timeout_passes() {
        let timeout = Duration::from_millis(200);
        set("conn_wait_test", json!({"state": "connecting"}));
        assert!(!wait_ready("conn_wait_test", timeout).await);
        let waiting = tokio::spawn(wait_ready("conn_wait_test", Duration::from_secs(5)));
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        set("conn_wait_test", json!({"state": "connected"}));
        assert!(waiting.await.unwrap());
        set("conn_wait_test", json!({"state": "auth_required"}));
        assert!(wait_ready("conn_wait_test", timeout).await);
        set("conn_wait_test", json!({"state": "error"}));
        assert!(!wait_ready("conn_wait_test", timeout).await);
    }

    #[test]
    fn states_merge_and_connected_follows_the_state() {
        set("conn_test", json!({"enabled": true, "state": "connected", "message": "ok"}));
        let conn = all()["conn_test"].clone();
        assert_eq!((conn["connected"].clone(), conn["message"].clone(), conn["name"].clone()), (json!(true), json!("ok"), json!("conn_test")));
        set("conn_test", json!({"state": "error", "connected": false}));
        assert_eq!(all()["conn_test"]["enabled"], true);
    }
}
