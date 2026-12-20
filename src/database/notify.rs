//! Collects user changes and sends them as one batched event (TS UserNotifyHelper), because chat
//! messages and watch time rewards change users constantly.
//! `notify_users_changed`: `{changed: [id], deleted: [id], reset?: true}`; `reset` means everything
//! may have changed (after a database restore).
use crate::{internal::runtime, server::registry};
use serde_json::json;
use std::{sync::{LazyLock, Mutex, MutexGuard}, time::Duration};
use tokio::task::AbortHandle;

const FLUSH_DELAY: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Pending { changed: Vec<String>, deleted: Vec<String>, timer: Option<AbortHandle> }

static PENDING: LazyLock<Mutex<Pending>> = LazyLock::new(Default::default);

fn pending() -> MutexGuard<'static, Pending> { PENDING.lock().unwrap_or_else(|e| e.into_inner()) }

fn schedule_flush(guard: &mut Pending) {
    if guard.timer.is_some() { return; }
    guard.timer = Some(runtime::spawn(async {
        tokio::time::sleep(FLUSH_DELAY).await;
        let payload = { let mut pending = pending(); pending.timer = None; (std::mem::take(&mut pending.changed), std::mem::take(&mut pending.deleted)) };
        if !payload.0.is_empty() || !payload.1.is_empty() { registry::notify("notify_users_changed", json!({"changed": payload.0, "deleted": payload.1})); }
    }).abort_handle());
}

/// TS `notifyUsersChanged`.
pub fn users_changed<'a>(ids: impl IntoIterator<Item = &'a str>) {
    let mut pending = pending();
    for id in ids.into_iter().filter(|id| !id.is_empty()) {
        if !pending.changed.iter().any(|known| known == id) { pending.changed.push(id.to_owned()); }
    }
    schedule_flush(&mut pending);
}

/// TS `notifyUserDeleted`.
pub fn user_deleted(id: &str) {
    let mut pending = pending();
    pending.changed.retain(|known| known != id);
    if !pending.deleted.iter().any(|known| known == id) { pending.deleted.push(id.to_owned()); }
    schedule_flush(&mut pending);
}

/// TS `notifyUsersReset`.
pub fn users_reset() {
    {
        let mut pending = pending();
        if let Some(timer) = pending.timer.take() { timer.abort(); }
        pending.changed.clear();
        pending.deleted.clear();
    }
    registry::notify("notify_users_changed", json!({"changed": [], "deleted": [], "reset": true}));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn changes_are_collected_once_and_deletes_win() {
        users_changed(["1", "2", "1", ""]);
        user_deleted("2");
        let pending = pending();
        assert_eq!((pending.changed.clone(), pending.deleted.clone()), (vec!["1".to_owned()], vec!["2".to_owned()]));
    }
}
