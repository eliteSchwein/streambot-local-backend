//! Handle to the main multi-threaded runtime.
//!
//! Network services have dedicated pools. Application work such as macros and
//! schedulers is spawned onto the main runtime.
use std::{future::Future, io, sync::OnceLock};
use tokio::{runtime::{Builder, Handle, Runtime}, task::JoinHandle};

static MAIN: OnceLock<Handle> = OnceLock::new();

/// Give each network service two workers without allocating a core-sized pool for each one.
pub fn network_pool(thread_name: &'static str) -> io::Result<Runtime> {
    Builder::new_multi_thread().worker_threads(2).thread_name(thread_name).enable_all().build()
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};
    use tokio::sync::oneshot;

    #[test]
    fn a_network_worker_can_run_while_its_sibling_is_busy() {
        let runtime = network_pool("streambot-test-worker").unwrap();
        assert_eq!(runtime.metrics().num_workers(), 2);
        let (started, ready) = oneshot::channel();
        let (release, gate) = mpsc::channel();
        let occupied = runtime.spawn(async move {
            started.send(()).unwrap();
            gate.recv_timeout(Duration::from_secs(5)).unwrap();
            std::thread::current().id()
        });
        let sibling = runtime.block_on(async {
            ready.await.unwrap();
            let result = tokio::time::timeout(Duration::from_secs(2), tokio::spawn(async {
                assert_eq!(std::thread::current().name(), Some("streambot-test-worker"));
                std::thread::current().id()
            })).await;
            release.send(()).unwrap();
            result.expect("second worker should run while the first is busy").unwrap()
        });
        assert_ne!(runtime.block_on(occupied).unwrap(), sibling);
    }
}
