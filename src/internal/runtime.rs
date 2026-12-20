//! Handle to the main multi-threaded runtime.
//!
//! The REST, WebSocket and Twitch servers each run on their own current-thread
//! runtime. Long-running background work (macros, schedulers, reconnect loops)
//! must not live on those, so it is spawned onto the main runtime instead.
use std::{future::Future, sync::OnceLock};
use tokio::{runtime::Handle, task::JoinHandle};

static MAIN: OnceLock<Handle> = OnceLock::new();

/// Call once from `main` while inside the main runtime.
pub fn init() {
    let _ = MAIN.set(Handle::current());
}

/// Spawn onto the main runtime. Falls back to the current runtime in tests.
pub fn spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    match MAIN.get() {
        Some(handle) => handle.spawn(future),
        None => tokio::spawn(future),
    }
}
