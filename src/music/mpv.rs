//! The mpv process and its JSON IPC (TS MusicHelper `mpvCommand`, `startMusicPlayer` spawn part and the
//! event socket). One short connection per command, like TS; a long one for the observed properties.
use super::{runtime_path, SOCKET};
use crate::internal::log;
use serde_json::{json, Value};
use std::{path::PathBuf, sync::{atomic::{AtomicU64, Ordering}, Arc, Mutex}, time::Duration};
use tokio::{io::{AsyncBufReadExt, AsyncWriteExt, BufReader}, net::UnixStream, sync::{watch, Notify}, task::AbortHandle};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(1);

pub fn socket_path() -> PathBuf { runtime_path(SOCKET) }

/// The running mpv: what stops it and how to wait for its end.
struct Player { kill: Arc<Notify>, exited: watch::Receiver<bool> }

static PLAYER: Mutex<Option<Player>> = Mutex::new(None);
static LISTENER: Mutex<Option<AbortHandle>> = Mutex::new(None);
static REQUEST_ID: AtomicU64 = AtomicU64::new(1);

pub fn is_running() -> bool { PLAYER.lock().unwrap_or_else(|e| e.into_inner()).is_some() }

/// Whether commands can reach mpv (TS `mpvProcess && existsSync(mpvSocketPath)`).
pub fn is_ready() -> bool { is_running() && socket_path().exists() }

fn parse_line(line: &str) -> Option<Value> { serde_json::from_str(line.trim()).ok() }

/// TS `mpvCommand`: the reply of mpv, `None` when it is not reachable (answers within a second).
pub async fn command(command: Vec<Value>) -> Option<Value> {
    let path = socket_path();
    if !path.exists() { return None; }
    log::debug(&format!("[mpv ipc] {}", Value::Array(command.clone())));
    let id = REQUEST_ID.fetch_add(1, Ordering::Relaxed);
    let exchange = async {
        let mut stream = UnixStream::connect(&path).await.ok()?;
        stream.write_all(format!("{}\n", json!({"command": command, "request_id": id})).as_bytes()).await.ok()?;
        let mut lines = BufReader::new(stream).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if line.trim().is_empty() { continue; }
            let Some(reply) = parse_line(&line) else { log::debug(&format!("[mpv ipc] invalid response: {line}")); continue };
            // Events of the player are not replies; ours carries the request id.
            if reply.get("event").is_some() { continue; }
            if reply.get("request_id").is_some_and(|reply_id| *reply_id != json!(id)) { continue; }
            return Some(reply);
        }
        None
    };
    match tokio::time::timeout(COMMAND_TIMEOUT, exchange).await {
        Ok(reply) => reply,
        Err(_) => { log::debug("[mpv ipc] timeout"); None }
    }
}

/// TS `mpvGetProperty`: the value, `Null` when there is none.
pub async fn get_property(name: &str) -> Value {
    command(vec![json!("get_property"), json!(name)]).await.and_then(|reply| reply.get("data").cloned()).unwrap_or(Value::Null)
}

// --- the process ------------------------------------------------------------------------------------------------

#[cfg(test)]
async fn spawn_process(_args: &[String]) -> std::io::Result<tokio::process::Child> { Err(std::io::Error::other("mpv is disabled in tests")) }
#[cfg(not(test))]
async fn spawn_process(args: &[String]) -> std::io::Result<tokio::process::Child> {
    use std::process::Stdio;
    tokio::process::Command::new("mpv").args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true).spawn()
}

async fn forward_output(stream: impl tokio::io::AsyncRead + Unpin) {
    let mut lines = BufReader::new(stream).lines();
    while let Ok(Some(line)) = lines.next_line().await { log::debug(&format!("[mpv] {}", line.trim())); }
}

/// Starts mpv; `on_exit` runs when it ended without being stopped by us.
pub async fn start(args: Vec<String>, on_exit: impl FnOnce() + Send + 'static) -> Result<(), String> {
    let mut child = spawn_process(&args).await.map_err(|error| error.to_string())?;
    if let Some(stdout) = child.stdout.take() { tokio::spawn(forward_output(stdout)); }
    if let Some(stderr) = child.stderr.take() { tokio::spawn(forward_output(stderr)); }
    let (kill, (exit_sender, exited)) = (Arc::new(Notify::new()), watch::channel(false));
    *PLAYER.lock().unwrap_or_else(|e| e.into_inner()) = Some(Player { kill: kill.clone(), exited });
    let stopped = kill.clone();
    crate::internal::runtime::spawn(async move {
        let killed = tokio::select! {
            status = child.wait() => { match status { Ok(status) => log::warn(&format!("[mpv] exited with {status}")), Err(error) => log::error(&format!("[mpv] failed: {error}")) } false }
            _ = stopped.notified() => { let _ = child.kill().await; true }
        };
        let _ = exit_sender.send(true);
        if !killed { *PLAYER.lock().unwrap_or_else(|e| e.into_inner()) = None; on_exit(); }
    });
    Ok(())
}

/// TS `stopMusicPlayer` for the process: `quit`, then a kill after a second; the socket file goes.
pub async fn stop() {
    let Some(player) = PLAYER.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
    command(vec![json!("quit")]).await;
    let mut exited = player.exited;
    if tokio::time::timeout(Duration::from_secs(1), exited.wait_for(|done| *done)).await.is_err() {
        player.kill.notify_one();
        let _ = tokio::time::timeout(Duration::from_secs(2), exited.wait_for(|done| *done)).await;
    }
    let _ = std::fs::remove_file(socket_path());
}

/// Kills a process whose socket never came up.
pub fn kill() { if let Some(player) = PLAYER.lock().unwrap_or_else(|e| e.into_inner()).take() { player.kill.notify_one(); } }

// --- events -----------------------------------------------------------------------------------------------------

/// What the event socket reports.
pub enum Event { EofReached, PlaylistPos(Value) }

/// TS `startMpvEventListener`: observes `eof-reached` and `playlist-pos`.
pub fn start_event_listener(handler: impl Fn(Event) + Send + Sync + 'static) {
    stop_event_listener();
    let path = socket_path();
    if !path.exists() { return; }
    let task = crate::internal::runtime::spawn(async move {
        let Ok(mut stream) = UnixStream::connect(&path).await else { log::debug("[mpv event] unavailable"); return };
        for (id, name) in [(1, "eof-reached"), (2, "playlist-pos")] {
            if stream.write_all(format!("{}\n", json!({"command": ["observe_property", id, name]})).as_bytes()).await.is_err() { return; }
        }
        let mut lines = BufReader::new(stream).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if line.trim().is_empty() { continue; }
            let Some(event) = parse_line(&line) else { log::debug(&format!("[mpv event] invalid response: {line}")); continue };
            if event["event"] != "property-change" { continue; }
            match event["name"].as_str() {
                Some("eof-reached") if event["data"] == json!(true) => handler(Event::EofReached),
                Some("playlist-pos") => handler(Event::PlaylistPos(event["data"].clone())),
                _ => {}
            }
        }
    });
    *LISTENER.lock().unwrap_or_else(|e| e.into_inner()) = Some(task.abort_handle());
}

pub fn stop_event_listener() { if let Some(task) = LISTENER.lock().unwrap_or_else(|e| e.into_inner()).take() { task.abort(); } }

/// A player entry without a process, for the tests with a fake socket.
#[cfg(test)]
pub fn install_dummy_player() {
    let (_, exited) = watch::channel(false);
    *PLAYER.lock().unwrap() = Some(Player { kill: Arc::new(Notify::new()), exited });
}

#[cfg(test)]
pub fn remove_dummy_player() { *PLAYER.lock().unwrap() = None; }
