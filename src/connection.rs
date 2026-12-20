//! The connections the panel shows in its header (TS ConnectionHelper): `twitch` and `cloud`.
//! `notify_connection_update`: `{twitch: {...}, cloud: {...}}`.
use crate::server::registry;
use serde_json::{json, Map, Value};
use std::sync::{LazyLock, Mutex, MutexGuard};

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
    let snapshot = {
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
        Value::Object(connections.clone())
    };
    registry::notify("notify_connection_update", snapshot);
}

/// The panels get the (still disconnected) states right away.
pub fn init() { registry::notify("notify_connection_update", all()); }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states_merge_and_connected_follows_the_state() {
        set("conn_test", json!({"enabled": true, "state": "connected", "message": "ok"}));
        let conn = all()["conn_test"].clone();
        assert_eq!((conn["connected"].clone(), conn["message"].clone(), conn["name"].clone()), (json!(true), json!("ok"), json!("conn_test")));
        set("conn_test", json!({"state": "error", "connected": false}));
        assert_eq!(all()["conn_test"]["enabled"], true);
    }
}
