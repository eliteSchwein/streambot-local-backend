use std::future::Future;
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

static BACKEND_READY: RwLock<bool> = RwLock::new(false);
static DASHBOARD_READY: RwLock<bool> = RwLock::new(false);
pub static IS_SAVING: RwLock<bool> = RwLock::new(false);

/// The components the boot loads, in the order they are shown. Each one is `pending`, `loading`,
/// `ready` or `failed`; there are no numbered steps, only what is done and what is still loading.
pub const COMPONENTS: [&str; 19] = [
    "cloud", "variables", "macros", "ollama", "system", "twitch", "obs", "yolobox", "game_info", "schedulers",
    "wled", "assets", "neopixel", "tts", "obs_filters", "auto_macros", "audio", "music_player", "event_index",
];

/// Components slower than this are logged with their duration to find what holds up the boot.
const SLOW_COMPONENT: Duration = Duration::from_millis(250);

struct Component {
    id: &'static str,
    state: &'static str,
    started: Option<Instant>,
    duration_ms: Option<u64>,
}

static BOOT_COMPONENTS: Mutex<Vec<Component>> = Mutex::new(Vec::new());

fn components_lock() -> std::sync::MutexGuard<'static, Vec<Component>> { BOOT_COMPONENTS.lock().unwrap_or_else(|e| e.into_inner()) }

fn pending(id: &'static str) -> Component { Component { id, state: "pending", started: None, duration_ms: None } }

pub fn reset() {
    *components_lock() = COMPONENTS.iter().map(|id| pending(id)).collect();
    set_dashboard_ready(false);
    set_ready(false);
    *IS_SAVING.write().unwrap() = false;
}

fn update(id: &'static str, change: impl FnOnce(&mut Component)) {
    let mut components = components_lock();
    if !components.iter().any(|component| component.id == id) { components.push(pending(id)); }
    if let Some(component) = components.iter_mut().find(|component| component.id == id) { change(component); }
    // Keep the published snapshots in the same order as concurrent component changes.
    crate::server::registry::notify("notify_startup_update", component_snapshot(&components));
}

/// The component started loading.
pub fn loading(id: &'static str) {
    update(id, |component| { component.state = "loading"; component.started = Some(Instant::now()); component.duration_ms = None; });
}

/// The component is loaded; slow ones are logged with their duration.
pub fn loaded(id: &'static str) {
    let mut took = None;
    update(id, |component| {
        let elapsed = component.started.map(|started| started.elapsed());
        component.state = "ready";
        component.duration_ms = elapsed.map(|elapsed| elapsed.as_millis() as u64);
        took = elapsed;
    });
    if let Some(elapsed) = took.filter(|elapsed| *elapsed >= SLOW_COMPONENT) {
        crate::internal::log::regular(&format!("component {id} took {}ms", elapsed.as_millis()));
    }
}

/// The component could not be loaded; the boot goes on without it.
pub fn failed(id: &'static str) {
    update(id, |component| {
        component.state = "failed";
        component.duration_ms = component.started.map(|started| started.elapsed().as_millis() as u64);
    });
}

/// Runs the loading of a component and keeps its status up to date.
pub async fn track<T>(id: &'static str, loading_task: impl Future<Output = T>) -> T {
    loading(id);
    let value = loading_task.await;
    loaded(id);
    value
}

/// `[{id, state, duration_ms?}]` in boot order.
fn component_snapshot(components: &[Component]) -> serde_json::Value {
    serde_json::Value::Array(components.iter().map(|component| {
        let mut entry = serde_json::json!({"id": component.id, "state": component.state});
        if let Some(duration) = component.duration_ms { entry["duration_ms"] = duration.into(); }
        entry
    }).collect())
}

pub fn is_ready() -> bool { *BACKEND_READY.read().unwrap() }
pub fn set_ready(ready: bool) { *BACKEND_READY.write().unwrap() = ready; }
pub fn dashboard_ready() -> bool { *DASHBOARD_READY.read().unwrap() || is_ready() }
pub fn set_dashboard_ready(ready: bool) { *DASHBOARD_READY.write().unwrap() = ready; }

/// The `/api/status` answer: whether the backend is ready and what each component is doing.
pub fn status() -> serde_json::Value {
    serde_json::json!({
        "ready": is_ready(),
        "dashboard_ready": dashboard_ready(),
        "components": component_snapshot(&components_lock()),
    })
}

/// Why connections are refused while the backend starts (TS `getUnreadyMessage`).
pub fn unready_message() -> &'static str { "Backend Loading" }

#[cfg(test)]
mod tests {
    use super::*;

    fn state_of(id: &str) -> serde_json::Value {
        status()["components"].as_array().unwrap().iter().find(|component| component["id"] == id).cloned().unwrap()
    }

    #[tokio::test]
    async fn components_go_from_loading_to_ready_with_their_duration() {
        loading("state_test_slow");
        assert_eq!(state_of("state_test_slow")["state"], "loading");
        assert_eq!(state_of("state_test_slow").get("duration_ms"), None);
        let value = track("state_test_slow", async { tokio::time::sleep(Duration::from_millis(20)).await; 7 }).await;
        assert_eq!(value, 7);
        let component = state_of("state_test_slow");
        assert_eq!(component["state"], "ready");
        assert!(component["duration_ms"].as_u64().unwrap() >= 20);
    }

    #[test]
    fn failed_components_are_reported_and_the_status_lists_every_component() {
        failed("state_test_failed");
        assert_eq!(state_of("state_test_failed")["state"], "failed");
        let status = status();
        assert_eq!(status["ready"], serde_json::json!(is_ready()));
        assert!(status["components"].as_array().unwrap().iter().any(|component| component["id"] == "state_test_failed"));
        assert!(status.get("bootup_stage").is_none());
    }
}
