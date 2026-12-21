//! Handle to the main multi-threaded runtime.
//!
//! Network services have dedicated pools. Application work such as macros and
//! schedulers is spawned onto the main runtime.
use std::{future::Future, io, sync::{OnceLock, atomic::{AtomicUsize, Ordering}}};
use tokio::{runtime::{Builder, Handle, Runtime}, task::JoinHandle};

static MAIN: OnceLock<Handle> = OnceLock::new();
const MAX_THREAD_NAME_LEN: usize = 15;
const MAIN_WORKER_COUNT: usize = 2;

fn thread_name(role: &str, index: usize) -> String {
    let mut index = index.to_string();
    if index.len() > MAX_THREAD_NAME_LEN - "sbbe-".len() - 1 {
        index = index[index.len() - (MAX_THREAD_NAME_LEN - "sbbe-".len() - 1)..].to_owned();
    }
    let name = format!("sbbe-{role}-{index}");
    if name.len() <= MAX_THREAD_NAME_LEN { return name; }
    let suffix = format!("-{index}");
    let role_len = MAX_THREAD_NAME_LEN.saturating_sub("sbbe-".len() + suffix.len());
    format!("sbbe-{}{suffix}", &role[..role_len.min(role.len())])
}

fn thread_name_fn(role: &'static str) -> impl Fn() -> String + Send + Sync + 'static {
    let next = AtomicUsize::new(0);
    move || thread_name(role, next.fetch_add(1, Ordering::Relaxed))
}

fn main_pool_thread_name(index: usize, worker_count: usize) -> String {
    if index < worker_count { thread_name("tokio", index) } else { thread_name("block", index - worker_count) }
}

/// Build the application runtime with two Tokio scheduler workers.
pub fn main_pool() -> io::Result<Runtime> {
    let next = AtomicUsize::new(0);
    // Tokio uses one naming callback for both pools and creates scheduler workers first.
    Builder::new_multi_thread().worker_threads(MAIN_WORKER_COUNT).thread_name_fn(move || {
        main_pool_thread_name(next.fetch_add(1, Ordering::Relaxed), MAIN_WORKER_COUNT)
    }).enable_all().build()
}

/// Give each network service two workers without allocating a core-sized pool for each one.
pub fn network_pool(role: &'static str) -> io::Result<Runtime> {
    Builder::new_multi_thread().worker_threads(2).thread_name_fn(thread_name_fn(role)).enable_all().build()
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
    use std::{ffi::CStr, sync::{mpsc, Arc, Barrier}, time::Duration};
    use tokio::sync::oneshot;


    #[cfg(target_os = "linux")]
    fn os_thread_name() -> String {
        let mut name = [0u8; 16];
        let result = unsafe { libc::prctl(libc::PR_GET_NAME, name.as_mut_ptr().cast::<libc::c_char>(), 0, 0, 0) };
        assert_eq!(result, 0);
        unsafe { CStr::from_ptr(name.as_ptr().cast()) }.to_string_lossy().into_owned()
    }

    #[cfg(not(target_os = "linux"))]
    fn os_thread_name() -> String { std::thread::current().name().unwrap().to_owned() }

    fn named_thread() -> (String, String) {
        (std::thread::current().name().unwrap().to_owned(), os_thread_name())
    }

    fn assert_application_thread_name(name: &str, role: &str) {
        let id = name.strip_prefix(&format!("sbbe-{role}-")).unwrap_or_else(|| panic!("unexpected application thread name for {role}: {name}"));
        assert!(!id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()));
        assert!(name.len() <= MAX_THREAD_NAME_LEN);
    }

    #[test]
    fn main_runtime_has_two_tokio_workers_with_zero_based_names() {
        let main_names = thread_name_fn("main");
        assert_eq!(main_names(), "sbbe-main-0");
        assert_eq!(main_names(), "sbbe-main-1");
        let cloud_names = thread_name_fn("cloud");
        assert_eq!(cloud_names(), "sbbe-cloud-0");
        assert_eq!(cloud_names(), "sbbe-cloud-1");

        let runtime = main_pool().unwrap();
        let worker_count = runtime.metrics().num_workers();
        assert_eq!(worker_count, MAIN_WORKER_COUNT);
        let barrier = Arc::new(Barrier::new(worker_count));
        let workers = runtime.block_on(async move {
            let tasks = (0..worker_count).map(|_| {
                let barrier = Arc::clone(&barrier);
                tokio::spawn(async move { barrier.wait(); named_thread() })
            }).collect::<Vec<_>>();
            futures_util::future::join_all(tasks).await.into_iter().map(Result::unwrap).collect::<Vec<_>>()
        });
        let mut names = Vec::with_capacity(worker_count);
        for (thread_name, os_name) in &workers {
            assert_application_thread_name(thread_name, "tokio");
            assert_eq!(os_name, thread_name);
            names.push(thread_name.clone());
        }
        names.sort_unstable();
        assert_eq!(names, ["sbbe-tokio-0", "sbbe-tokio-1"]);
    }

    #[test]
    fn thread_names_keep_large_ids_inside_linux_limit() {
        assert_eq!(thread_name("cloud", 0), "sbbe-cloud-0");
        let large_name = thread_name("twitch", usize::MAX);
        assert!(large_name.len() <= MAX_THREAD_NAME_LEN);
        assert!(large_name.ends_with("-709551615"));
        assert_eq!(main_pool_thread_name(0, 2), "sbbe-tokio-0");
        assert_eq!(main_pool_thread_name(1, 2), "sbbe-tokio-1");
        assert_eq!(main_pool_thread_name(2, 2), "sbbe-block-0");
    }

    #[test]
    fn network_runtimes_have_service_specific_names() {
        let cloud_runtime = network_pool("cloud").unwrap();
        let cloud_name = cloud_runtime.block_on(async {
            tokio::spawn(async { named_thread() }).await.unwrap()
        });
        assert_application_thread_name(&cloud_name.0, "cloud");
        assert_eq!(cloud_name.1, cloud_name.0);

        let twitch_runtime = network_pool("twitch").unwrap();
        let twitch_name = twitch_runtime.block_on(async {
            tokio::spawn(async { named_thread() }).await.unwrap()
        });
        assert_application_thread_name(&twitch_name.0, "twitch");
        assert_eq!(twitch_name.1, twitch_name.0);
        assert_ne!(cloud_name.0, twitch_name.0);
    }

    #[test]
    fn main_blocking_workers_have_distinct_names() {
        let runtime = main_pool().unwrap();
        let task_count = runtime.metrics().num_workers() + 2;
        let barrier = Arc::new(Barrier::new(task_count));
        let handle = runtime.handle().clone();
        let tasks = (0..task_count).map(|_| {
            let barrier = Arc::clone(&barrier);
            handle.spawn_blocking(move || { barrier.wait(); named_thread() })
        }).collect::<Vec<_>>();
        let workers = runtime.block_on(async move {
            futures_util::future::join_all(tasks).await.into_iter().map(Result::unwrap).collect::<Vec<_>>()
        });
        let mut blocking_names = Vec::new();

        for (thread_name, os_name) in &workers {
            if thread_name.starts_with("sbbe-tokio-") {
                assert_application_thread_name(thread_name, "tokio");
            } else {
                assert_application_thread_name(thread_name, "block");
                blocking_names.push(thread_name.clone());
            }
            assert_eq!(os_name, thread_name);
        }
        blocking_names.sort_unstable();
        blocking_names.dedup();
        assert!(blocking_names.len() >= 2, "expected concurrent blocking workers, got {blocking_names:?}");
    }

    #[test]
    fn a_network_worker_can_run_while_its_sibling_is_busy() {
        let runtime = network_pool("test").unwrap();
        assert_eq!(runtime.metrics().num_workers(), 2);
        let (started, ready) = oneshot::channel();
        let (release, gate) = mpsc::channel();
        let occupied = runtime.spawn(async move {
            started.send(()).unwrap();
            gate.recv_timeout(Duration::from_secs(5)).unwrap();
            named_thread()
        });
        let sibling = runtime.block_on(async {
            ready.await.unwrap();
            let result = tokio::time::timeout(Duration::from_secs(2), tokio::spawn(async {
                named_thread()
            })).await;
            release.send(()).unwrap();
            result.expect("second worker should run while the first is busy").unwrap()
        });
        let occupied = runtime.block_on(occupied).unwrap();
        for (thread_name, os_name) in [&occupied, &sibling] {
            assert_application_thread_name(thread_name, "test");
            assert_eq!(os_name, thread_name);
        }
        assert_ne!(occupied.0, sibling.0);
        let mut ids = [occupied.0, sibling.0].map(|name| name.strip_prefix("sbbe-test-").unwrap().parse::<usize>().unwrap());
        ids.sort_unstable();
        assert_eq!(ids, [0, 1]);
    }
}
