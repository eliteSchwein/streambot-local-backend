//! Reload after a settings change (TS App.ts `reload()` / ConfigHelper `scheduleReload`).
//! Every domain adds the part it has to redo with [`register`]; a reload runs them in order
//! between two `notify_reload_update` messages and then triggers `event_system_configreload`.
use crate::{internal::log, macros, server::registry};
use futures_util::future::BoxFuture;
use serde_json::{json, Map, Value};
use std::{sync::Mutex, time::Duration};

type Hook = Box<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

static HOOKS: Mutex<Vec<(&'static str, Hook)>> = Mutex::new(Vec::new());
static PENDING: Mutex<Option<tokio::task::JoinHandle<()>>> = Mutex::new(None);

/// Adds the work a domain does again on reload.
pub fn register(name: &'static str, hook: impl Fn() -> BoxFuture<'static, ()> + Send + Sync + 'static) {
    HOOKS.lock().unwrap_or_else(|e| e.into_inner()).push((name, Box::new(hook)));
}

/// Settings that do not need a reload when they change.
const LIVE_SETTINGS: [&str; 6] = ["tts", "cava", "touch_wallpaper", "virtual_audio_cables", "touch_dashboard", "local_admin_panel"];

fn needs_reload(previous: &Value, next: &Value) -> bool {
    let without_live = |settings: &Value| {
        let mut settings = settings.clone();
        if let Some(map) = settings.as_object_mut() { for key in LIVE_SETTINGS { map.remove(key); } }
        settings
    };
    without_live(previous) != without_live(next)
}

/// Starts listening to settings changes.
pub fn init() {
    crate::config::settings::subscribe(|previous, next| if needs_reload(previous, next) { schedule(); });
}

/// A reload in 250 ms; further requests in that time restart the wait.
pub fn schedule() {
    let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(previous) = pending.take() { previous.abort(); }
    *pending = Some(crate::internal::runtime::spawn(async {
        tokio::time::sleep(Duration::from_millis(250)).await;
        run().await;
    }));
}

async fn lifecycle_macro(name: &str) {
    if macros::store::get_or_load(name).await.is_some() { macros::trigger(name, Map::new()).await; }
}

/// `event_system_poweron` / `event_system_poweroff`, if the macro exists.
pub async fn lifecycle(name: &str) { lifecycle_macro(name).await }

pub async fn run() {
    log::notice("init reload");
    registry::notify("notify_reload_update", json!({"finished": false}));
    let futures: Vec<_> = {
        let hooks = HOOKS.lock().unwrap_or_else(|e| e.into_inner());
        hooks.iter().map(|(name, hook)| (*name, hook())).collect()
    };
    for (name, future) in futures {
        log::debug(&format!("reload {name}"));
        future.await;
    }
    log::success("reload finished");
    crate::config::api::emit_update();
    lifecycle_macro("event_system_configreload").await;
    registry::notify("notify_reload_update", json!({"finished": true}));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_settings_do_not_reload() {
        let before = json!({"language": "en", "tts": {"enabled": false}, "touch_wallpaper": "a"});
        assert!(!needs_reload(&before, &json!({"language": "en", "tts": {"enabled": true}, "touch_wallpaper": "b"})));
        assert!(needs_reload(&before, &json!({"language": "de", "tts": {"enabled": false}, "touch_wallpaper": "a"})));
    }
}
