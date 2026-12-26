//! What MCP clients did lately, for the markers in the panel (`notify_mcp_activity`). Only names and
//! paths, never contents, values or error texts. Old entries are dropped here instead of in the
//! panel, whose clock may differ.
use crate::{internal::runtime, server::registry};
use serde_json::{json, Map, Value};
use std::{collections::VecDeque, sync::{atomic::{AtomicU64, Ordering}, Mutex, MutexGuard}, time::Duration};

const KEEP: Duration = Duration::from_secs(10 * 60);
/// How long a read or edit is still shown as going on: it only takes milliseconds, too short to see.
/// Not longer, since nothing tells whether the client will come back to the file.
const ACTIVE: Duration = Duration::from_secs(5);
const MAX_ENTRIES: usize = 50;

static ENTRIES: Mutex<VecDeque<Value>> = Mutex::new(VecDeque::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn entries() -> MutexGuard<'static, VecDeque<Value>> { ENTRIES.lock().unwrap_or_else(|error| error.into_inner()) }

/// Called with the entries locked, so the panels get the changes in order. Newest first.
fn publish(entries: &VecDeque<Value>) { registry::notify("notify_mcp_activity", json!({"entries": entries})); }

/// What a call touches: `action` (`read`, `change`, `delete` or `run`), the `kind` (a folder or an area
/// of the panel) and the `path` of the file, the name of the macro it runs or the key of the variable.
/// `detail` is for calls without a path.
fn describe(tool: &str, changes: bool, arguments: &Map<String, Value>) -> Value {
    let text = |key: &str| arguments.get(key).and_then(Value::as_str);
    match tool {
        "read_file" => json!({"action": "read", "kind": text("kind"), "path": text("path")}),
        "list_files" => json!({"action": "read", "kind": text("kind"), "path": text("path").filter(|path| !path.is_empty())}),
        "delete_file" => json!({"action": "delete", "kind": text("kind"), "path": text("path")}),
        "write_file" | "upload_file" => json!({"action": "change", "kind": text("kind"), "path": text("path")}),
        "move_file" => json!({"action": "change", "kind": text("kind"), "path": text("target")}),
        "get_variable" => json!({"action": "read", "kind": "variable", "path": text("key")}),
        "list_variables" => json!({"action": "read", "kind": "variable"}),
        "delete_variable" => json!({"action": "delete", "kind": "variable", "path": text("key")}),
        "set_variable" => json!({"action": "change", "kind": "variable", "path": text("key")}),
        "run_macro" => json!({"action": "run", "kind": "macro", "path": text("macro")}),
        "list_dashboard_cards" => json!({"action": "read", "kind": "dashboard_card"}),
        "save_dashboard_card" => json!({"action": "change", "kind": "dashboard_card", "path": text("path").or(arguments.get("card").and_then(|card| card["name"].as_str()))}),
        "use_dashboard_card" => json!({"action": "run", "kind": "dashboard_card", "path": text("card"), "detail": text("control")}),
        "get_state" => json!({"action": "read", "kind": text("area").and_then(area), "detail": text("area")}),
        "get_music" => json!({"action": "read", "kind": "music"}),
        "control_music" => json!({"action": "run", "kind": "music", "detail": text("action")}),
        "list_events" => json!({"action": "read", "kind": "events", "detail": text("channel").filter(|channel| !channel.is_empty())}),
        "get_event" => json!({"action": "read", "kind": "events", "path": text("event")}),
        "save_event" => json!({"action": "change", "kind": "events", "path": text("event")}),
        "delete_event" => json!({"action": "delete", "kind": "events", "path": text("event")}),
        "simulate_event" => json!({"action": "run", "kind": "events", "path": text("event")}),
        "list_users" => json!({"action": "read", "kind": "users"}),
        "get_user" => json!({"action": "read", "kind": "users", "path": text("id")}),
        "update_user" | "change_balance" => json!({"action": "change", "kind": "users", "path": text("id")}),
        "delete_user" => json!({"action": "delete", "kind": "users", "path": text("id")}),
        "list_money_systems" => json!({"action": "read", "kind": "money"}),
        "get_leaderboard" => json!({"action": "read", "kind": "money", "path": text("currency")}),
        "save_money_system" | "delete_money_system" => {
            let id = arguments.get("id").filter(|id| id.is_number()).map(Value::to_string);
            json!({"action": if tool == "save_money_system" { "change" } else { "delete" }, "kind": "money", "path": id.as_deref().or(text("key"))})
        }
        "get_audio" => json!({"action": "read", "kind": "audio"}),
        "save_audio_preset" => json!({"action": "change", "kind": "audio", "path": text("preset")}),
        "delete_audio_preset" => json!({"action": "delete", "kind": "audio", "path": text("preset")}),
        "control_audio" => json!({"action": "run", "kind": "audio", "detail": text("action")}),
        "check_updates" => json!({"action": "read", "kind": "system"}),
        "list_obs_scenes" => json!({"action": "read", "kind": "obs"}),
        "obs_request" => json!({"action": "run", "kind": "obs", "detail": text("request_type")}),
        "call_api" => {
            let method = text("method").unwrap_or_default();
            let params = arguments.get("params").cloned().unwrap_or(Value::Null);
            let mut call = describe_api(method, &params);
            call["detail"] = json!(method);
            call
        }
        _ => {
            let detail = text("context");
            json!({"action": if changes { "run" } else { "read" }, "detail": detail})
        }
    }
}

/// The page of the panel an API or a state belongs to, by the start of its name.
fn area(name: &str) -> Option<&'static str> {
    [("events", "events"), ("music", "music"), ("obs", "obs"), ("update", "system"), ("system", "system"), ("audio", "audio"), ("users", "users"), ("currencies", "money"), ("category_library", "categories")]
        .iter().find(|(prefix, _)| name.starts_with(prefix)).map(|(_, area)| *area)
}

/// `call_api` reaches the same files through the APIs of the panel.
fn describe_api(method: &str, params: &Value) -> Value {
    if method == "trigger_macro" { return json!({"action": "run", "kind": "macro", "path": params["macro"].as_str()}); }
    if method == "events_simulate" { return json!({"action": "run", "kind": "events", "path": params["configName"].as_str().or(params["name"].as_str())}); }
    if method == "dashboard_card_run" { return json!({"action": "run", "kind": "dashboard_card", "path": params["card"].as_str()}); }
    if method == "toggle_auto_macro" { return json!({"action": "change", "kind": "auto_macro", "path": params["name"].as_str()}); }
    let path = ["target", "path", "file", "filename", "name", "key", "id"].iter().find_map(|key| params[*key].as_str());
    let kinds = super::tools::KINDS.iter().copied().chain(["variables"]);
    let Some((kind, operation)) = kinds.filter_map(|kind| Some((kind, method.strip_prefix(kind)?.strip_prefix('_')?))).next() else {
        let action = match method.rsplit('_').next() { Some("get" | "list" | "status" | "state" | "refresh" | "playlist" | "requests" | "scenes" | "top" | "info") => "read", Some("delete" | "remove") => "delete", Some("save" | "update" | "balance") => "change", _ => "run" };
        return json!({"action": action, "kind": area(method), "path": path.filter(|_| action != "run")});
    };
    let action = match operation {
        "read" | "list" | "cards" | "get" | "exists" | "metadata" | "template_variables" => "read",
        "delete" => "delete",
        "edit" | "save" | "set" | "move" | "toggle" | "create_folder" | "compress" | "delete_compressed" => "change",
        _ => return json!({"action": "run", "kind": kind}),
    };
    json!({"action": action, "kind": if kind == "variables" { "variable" } else { kind }, "path": path})
}

/// Shows a call of `client`; answers the id for `finish`.
pub fn begin(client: &str, tool: &str, changes: bool, arguments: &Map<String, Value>) -> u64 {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let mut entry = json!({"id": id, "client": client, "tool": tool, "state": "running", "active": true, "time": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)});
    if let (Some(entry), Value::Object(target)) = (entry.as_object_mut(), describe(tool, changes, arguments)) { entry.extend(target.into_iter().filter(|(_, value)| !value.is_null())); }
    let mut entries = entries();
    // The client moved on: what it finished before is over.
    for earlier in entries.iter_mut().filter(|earlier| earlier["client"] == client && earlier["state"] != "running") { earlier["active"] = json!(false); }
    entries.push_front(entry);
    entries.truncate(MAX_ENTRIES);
    publish(&entries);
    id
}

pub fn finish(id: u64, result: &Result<Value, String>) {
    let mut entries = entries();
    let Some(entry) = entries.iter_mut().find(|entry| entry["id"] == id) else { return };
    entry["state"] = json!(if result.is_ok() { "done" } else { "failed" });
    // Nothing goes on after a macro ran, a file is gone or a call failed.
    let active = result.is_ok() && (entry["action"] == "read" || entry["action"] == "change");
    entry["active"] = json!(active);
    // A file can be read by its name: the answer has the path the panel knows it by.
    let path = result.as_ref().ok().and_then(|result| result["path"].as_str().or(result["event"].as_str()));
    if let (Some(path), true) = (path, entry["kind"] != "variable" && entry.get("path").is_some()) { entry["path"] = json!(path); }
    // The panel shows viewers by name.
    let viewer = result.as_ref().ok().and_then(|result| result["user"]["display_name"].as_str());
    if let (Some(viewer), true) = (viewer, entry["kind"] == "users") { entry["detail"] = json!(viewer); }
    publish(&entries);
    drop(entries);
    runtime::spawn(async move {
        tokio::time::sleep(ACTIVE).await;
        if active { settle(id); }
        tokio::time::sleep(KEEP - ACTIVE).await;
        remove(id);
    });
}

fn settle(id: u64) {
    let mut entries = entries();
    let Some(entry) = entries.iter_mut().find(|entry| entry["id"] == id && entry["active"] == true) else { return };
    entry["active"] = json!(false);
    publish(&entries);
}

fn remove(id: u64) {
    let mut entries = entries();
    entries.retain(|entry| entry["id"] != id);
    publish(&entries);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(value: Value) -> Map<String, Value> { value.as_object().unwrap().clone() }
    fn find(id: u64) -> Option<Value> {
        let shown = registry::get().snapshot("notify_mcp_activity").unwrap();
        shown["entries"].as_array().unwrap().iter().find(|entry| entry["id"] == id).cloned()
    }

    #[tokio::test]
    async fn a_call_is_shown_without_its_content_until_it_expires() {
        let id = begin("Laptop", "write_file", true, &arguments(json!({"kind": "commands", "path": "wc", "content": "secret"})));
        let entry = find(id).unwrap();
        assert_eq!((&entry["client"], &entry["action"], &entry["kind"], &entry["state"]), (&json!("Laptop"), &json!("change"), &json!("commands"), &json!("running")));
        assert!(!entry.to_string().contains("secret"));
        finish(id, &Ok(json!({"path": "command_wc.yaml", "content": "secret"})));
        let entry = find(id).unwrap();
        assert_eq!((&entry["path"], &entry["state"], &entry["active"]), (&json!("command_wc.yaml"), &json!("done"), &json!(true)));
        assert!(!entry.to_string().contains("secret"));

        let failed = begin("Laptop", "obs_request", true, &arguments(json!({"request_type": "GetVersion"})));
        finish(failed, &Err("secret".into()));
        let entry = find(failed).unwrap();
        assert_eq!((&entry["action"], &entry["detail"], &entry["state"], entry.get("path")), (&json!("run"), &json!("GetVersion"), &json!("failed"), None));
        assert!(!entry.to_string().contains("secret"));
        assert_eq!(entry["active"], false);
        let ran = begin("Laptop", "run_macro", true, &arguments(json!({"macro": "m"})));
        assert_eq!(find(ran).unwrap()["active"], true);
        finish(ran, &Ok(json!({})));
        assert_eq!(find(ran).unwrap()["active"], false);
        remove(ran);
        assert_eq!(find(id).unwrap()["active"], false, "the next call of the client ends it");
        let read = begin("Laptop", "read_file", false, &arguments(json!({"kind": "macro", "path": "m.yaml"})));
        let other = begin("Phone", "get_status", false, &Map::new());
        finish(read, &Ok(json!({})));
        assert_eq!((&find(read).unwrap()["active"], &find(other).unwrap()["active"]), (&json!(true), &json!(true)));
        settle(read);
        assert_eq!(find(read).unwrap()["active"], false);
        remove(read);
        remove(other);
        remove(id);
        assert!(find(id).is_none() && find(failed).is_some());
        remove(failed);
    }

    #[test]
    fn api_calls_name_the_file_they_touch() {
        let tool = |name: &str, input: Value| {
            let mut shown = describe(name, true, &arguments(input));
            if let Some(shown) = shown.as_object_mut() { shown.retain(|_, value| !value.is_null()); }
            shown
        };
        let call = |method: &str, params: Value| tool("call_api", json!({"method": method, "params": params}));
        assert_eq!(call("channel_points_edit", json!({"path": "a.yaml", "content": "x"})), json!({"action": "change", "kind": "channel_points", "path": "a.yaml", "detail": "channel_points_edit"}));
        assert_eq!(call("auto_macro_move", json!({"source": "a", "target": "b"}))["path"], "b");
        assert_eq!(call("trigger_macro", json!({"macro": "m"})), json!({"action": "run", "kind": "macro", "path": "m", "detail": "trigger_macro"}));
        assert_eq!(call("dashboard_card_save", json!({"path": "a.yaml"})), json!({"action": "change", "kind": "dashboard_card", "path": "a.yaml", "detail": "dashboard_card_save"}));
        assert_eq!((&call("dashboard_card_run", json!({"card": "a.yaml"}))["path"], &call("dashboard_card_cards", json!({}))["action"]), (&json!("a.yaml"), &json!("read")));
        assert_eq!(tool("save_dashboard_card", json!({"card": {"name": "New"}})), json!({"action": "change", "kind": "dashboard_card", "path": "New"}));
        assert_eq!(call("set_volume", json!({"path": "x"})), json!({"action": "run", "detail": "set_volume"}));
        assert_eq!(call("media_delete", json!({"path": "a.png"})), json!({"action": "delete", "kind": "media", "path": "a.png", "detail": "media_delete"}));
        assert_eq!(call("media_create_folder", json!({"path": "", "name": "x"}))["action"], "change");
        assert_eq!(call("variables_delete", json!({"key": "score"}))["kind"], "variable");
        assert_eq!((&call("music_next", json!({}))["kind"], &call("music_status", json!({}))["action"]), (&json!("music"), &json!("read")));
        assert_eq!(call("users_balance", json!({"id": "7", "amount": 5})), json!({"action": "change", "kind": "users", "path": "7", "detail": "users_balance"}));
        assert_eq!(tool("delete_money_system", json!({"id": 3})), json!({"action": "delete", "kind": "money", "path": "3"}));
        assert_eq!(call("music_playlist_delete", json!({"filename": "a.mp3"}))["path"], "a.mp3");
        assert_eq!(tool("delete_file", json!({"kind": "media", "path": "a.png"}))["action"], "delete");
        assert_eq!(tool("list_events", json!({"channel": "obs"})), json!({"action": "read", "kind": "events", "detail": "obs"}));
        assert_eq!(tool("list_events", json!({})), json!({"action": "read", "kind": "events"}));
        assert_eq!(tool("get_state", json!({"area": "updates"})), json!({"action": "read", "kind": "system", "detail": "updates"}));
    }
}
