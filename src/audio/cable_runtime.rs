//! The virtual audio cables at runtime (TS VirtualAudioCableHelper): a null sink per enabled cable
//! and an ffmpeg process that publishes the sink's monitor to MediaMTX (WebRTC for the overlay).
use super::{pulse, virtual_cable::{self, Cable}};
use crate::{internal::{log, runtime}, server::registry};
use serde_json::{json, Value};
use std::{sync::{Mutex, MutexGuard}, time::{Duration, Instant}};
use tokio::task::AbortHandle;

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: u32 = 2;
const OPUS_BITRATE: u32 = 320_000;
const PUBLISHER_RESTART_DELAY: Duration = Duration::from_millis(1_500);
const PUBLISHER_RESTART_LOG_INTERVAL: Duration = Duration::from_secs(30);

struct CableRuntime {
    config: Cable,
    sink_name: String,
    publisher: Option<AbortHandle>,
    restart_timer: Option<AbortHandle>,
    stopping: bool,
    sink_ready: bool,
    published: bool,
    last_restart_log: Option<Instant>,
}

static RUNTIMES: Mutex<Vec<CableRuntime>> = Mutex::new(Vec::new());

fn runtimes() -> MutexGuard<'static, Vec<CableRuntime>> { RUNTIMES.lock().unwrap_or_else(|e| e.into_inner()) }

fn env_or(name: &str, default: &str) -> String { std::env::var(name).ok().filter(|value| !value.trim().is_empty()).unwrap_or_else(|| default.to_owned()) }

fn rtsp_base() -> String { env_or("STREAMBOT_MEDIAMTX_RTSP_URL", "rtsp://127.0.0.1:8554").trim_end_matches('/').to_owned() }
fn webrtc_port() -> u32 { env_or("STREAMBOT_MEDIAMTX_WEBRTC_PORT", "8889").parse::<f64>().ok().filter(|port| port.is_finite()).map_or(8889, |port| port.max(1.0) as u32) }
fn path_prefix() -> String { let prefix = env_or("STREAMBOT_MEDIAMTX_PATH_PREFIX", "streambot"); let trimmed = prefix.trim().trim_matches('/').to_owned(); if trimmed.is_empty() { "streambot".into() } else { trimmed } }

fn media_path(id: &str) -> String { format!("{}/{}", path_prefix(), virtual_cable::sanitize_id(id)) }
fn publish_url(id: &str) -> String { format!("{}/{}", rtsp_base(), media_path(id)) }

fn payload(runtime: &CableRuntime) -> Value {
    json!({
        "cable": runtime.config.id, "device": runtime.config.name, "sink_name": runtime.sink_name, "active": runtime.published, "sink_ready": runtime.sink_ready,
        "transport": "webrtc", "codec": "opus", "sample_rate": SAMPLE_RATE, "channels": CHANNELS, "bitrate": OPUS_BITRATE,
        "whep": {"port": webrtc_port(), "path": format!("/{}/whep", media_path(&runtime.config.id))},
    })
}

/// TS `emitState`.
fn emit_state() {
    let cables: Vec<Value> = runtimes().iter().map(payload).collect();
    registry::notify("notify_virtual_audio_cables", json!({"cables": cables}));
}

/// TS `getVirtualAudioCables`.
#[allow(dead_code)] // PORT-LINK: the initial websocket send of a client that registers late
pub fn cables() -> Vec<Value> { sync_definitions(); runtimes().iter().map(payload).collect() }

fn enabled_cables() -> Vec<Cable> { virtual_cable::cables().into_iter().filter(|cable| cable.enabled).collect() }

/// TS `syncRuntimeDefinitions`: runtimes follow the enabled cables of the settings.
fn sync_definitions() {
    let configs = enabled_cables();
    let mut runtimes = runtimes();
    runtimes.retain_mut(|runtime| {
        let keep = configs.iter().any(|config| config.id == runtime.config.id);
        if !keep { stop(runtime, "cable_removed"); }
        keep
    });
    for config in configs {
        match runtimes.iter_mut().find(|runtime| runtime.config.id == config.id) {
            Some(existing) => {
                if existing.config.name != config.name { existing.sink_ready = false; }
                existing.sink_name = virtual_cable::sink_name(&config.id);
                existing.config = config;
            }
            None => runtimes.push(CableRuntime { sink_name: virtual_cable::sink_name(&config.id), config, publisher: None, restart_timer: None, stopping: false, sink_ready: false, published: false, last_restart_log: None }),
        }
    }
}

fn stop(runtime: &mut CableRuntime, reason: &str) {
    runtime.stopping = true;
    if let Some(timer) = runtime.restart_timer.take() { timer.abort(); }
    // Dropping the watcher kills the ffmpeg process (kill_on_drop).
    if let Some(publisher) = runtime.publisher.take() { publisher.abort(); }
    runtime.published = false;
    log::regular(&format!("virtual audio WebRTC publisher stopped: {} ({reason})", runtime.config.id));
}

/// TS `cleanupRemovedVirtualSinks`: null sinks of cables that no longer exist.
async fn cleanup_removed_sinks() {
    let wanted: Vec<String> = enabled_cables().iter().map(|cable| virtual_cable::sink_name(&cable.id)).collect();
    let modules = match pulse::run(&["list", "modules", "short"]).await {
        Ok(modules) => modules,
        Err(error) => { log::warn(&format!("listing virtual audio output modules failed: {error}")); return; }
    };
    for line in modules.lines() {
        let line = line.trim();
        if line.is_empty() || !line.contains("module-null-sink") { continue; }
        let Some(module_id) = line.split_whitespace().next() else { continue };
        let name = line.split_whitespace().find_map(|part| part.strip_prefix("sink_name=")).map(|name| name.trim_matches(|c| c == '"' || c == '\'').to_owned());
        let Some(name) = name.filter(|name| name.starts_with("streambot_virtual_")) else { continue };
        if wanted.contains(&name) { continue; }
        match pulse::run(&["unload-module", module_id]).await {
            Ok(_) => log::regular(&format!("removed virtual audio output: {name}")),
            Err(error) => log::warn(&format!("removing virtual audio output {name} failed: {error}")),
        }
    }
}

async fn sink_exists(name: &str) -> bool {
    pulse::run(&["list", "sinks", "short"]).await.is_ok_and(|output| output.lines().any(|line| line.split_whitespace().nth(1) == Some(name)))
}

fn set_sink_ready(id: &str, ready: bool) { if let Some(runtime) = runtimes().iter_mut().find(|runtime| runtime.config.id == id) { runtime.sink_ready = ready; } }

/// TS `ensureVirtualSink`.
async fn ensure_sink(cable: &Cable, sink: &str) -> Result<(), String> {
    let description = &cable.name;
    if sink_exists(sink).await {
        set_sink_ready(&cable.id, true);
        let _ = pulse::run_owned(&["update-sink-proplist".to_owned(), sink.to_owned(), format!("device.description={description}"), format!("node.description={description}"), format!("node.nick={description}")]).await;
        return Ok(());
    }
    let properties = [format!("device.description=\"{description}\""), format!("node.description=\"{description}\""), format!("node.nick=\"{description}\""), "node.virtual=true".into(),
        "node.hidden=false".into(), "device.api=virtual".into(), "media.class=Audio/Sink".into(), format!("streambot.virtual_audio_cable={}", cable.id)].join(" ");
    let args = ["load-module".to_owned(), "module-null-sink".to_owned(), format!("sink_name={sink}"), format!("rate={SAMPLE_RATE}"), format!("channels={CHANNELS}"), format!("sink_properties={properties}")];
    if let Err(error) = pulse::run_owned(&args).await {
        if !sink_exists(sink).await { set_sink_ready(&cable.id, false); return Err(format!("creating {description} failed: {error}")); }
    }
    set_sink_ready(&cable.id, true);
    log::notice(&format!("virtual audio output ready: {description} ({sink})"));
    Ok(())
}

/// The ffmpeg arguments that publish a sink monitor as Opus over RTSP.
fn publisher_args(sink: &str, url: &str) -> Vec<String> {
    ["-hide_banner", "-loglevel", "warning", "-f", "pulse", "-i", &format!("{sink}.monitor"), "-vn", "-ac", &CHANNELS.to_string(), "-ar", &SAMPLE_RATE.to_string(), "-c:a", "libopus",
        "-b:a", &OPUS_BITRATE.to_string(), "-vbr", "on", "-compression_level", "10", "-application", "audio", "-frame_duration", "20", "-f", "rtsp", "-rtsp_transport", "tcp", url]
        .iter().map(|arg| (*arg).to_owned()).collect()
}

fn schedule_restart(id: &str) {
    let id = id.to_owned();
    let mut runtimes = runtimes();
    let Some(runtime) = runtimes.iter_mut().find(|runtime| runtime.config.id == id) else { return };
    if runtime.stopping || runtime.restart_timer.is_some() { return; }
    let key = id.clone();
    runtime.restart_timer = Some(runtime::spawn(async move {
        tokio::time::sleep(PUBLISHER_RESTART_DELAY).await;
        let stopping = { let mut runtimes = self::runtimes(); runtimes.iter_mut().find(|r| r.config.id == key).map(|r| { r.restart_timer = None; r.stopping }) };
        if stopping == Some(false) { start_publisher(&key).await; }
    }).abort_handle());
}

/// TS `startPublisher`.
async fn start_publisher(id: &str) {
    let Some((cable, sink)) = runtimes().iter().find(|runtime| runtime.config.id == id).filter(|runtime| runtime.publisher.is_none()).map(|runtime| (runtime.config.clone(), runtime.sink_name.clone())) else { return };
    if let Err(error) = ensure_sink(&cable, &sink).await {
        log::warn(&format!("virtual audio cable {id} unavailable: {error}"));
        schedule_restart(id);
        return;
    }

    let ffmpeg = crate::config::settings::section("asset_tune")["ffmpeg_bin"].as_str().filter(|bin| !bin.is_empty()).unwrap_or("ffmpeg").to_owned();
    let url = publish_url(id);
    let Some(child) = spawn_publisher(&ffmpeg, &sink, &url) else { schedule_restart(id); return };

    let key = id.to_owned();
    let watcher = runtime::spawn(watch_publisher(key.clone(), child)).abort_handle();
    {
        let mut runtimes = runtimes();
        let Some(runtime) = runtimes.iter_mut().find(|runtime| runtime.config.id == id) else { watcher.abort(); return };
        runtime.stopping = false;
        runtime.publisher = Some(watcher);
        runtime.published = true;
    }
    emit_state();
    log::notice(&format!("virtual audio WebRTC publisher started: {} -> {url}", cable.name));
}

#[cfg(not(test))]
fn spawn_publisher(ffmpeg: &str, sink: &str, url: &str) -> Option<tokio::process::Child> {
    match tokio::process::Command::new(ffmpeg).args(publisher_args(sink, url)).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped()).kill_on_drop(true).spawn() {
        Ok(child) => Some(child),
        Err(error) => { log::warn(&format!("virtual audio publisher failed: {error}")); None }
    }
}

/// The tests never start ffmpeg.
#[cfg(test)]
fn spawn_publisher(_ffmpeg: &str, _sink: &str, _url: &str) -> Option<tokio::process::Child> { None }

#[cfg(not(test))]
async fn watch_publisher(id: String, mut child: tokio::process::Child) {
    use tokio::io::{AsyncBufReadExt, BufReader};
    if let Some(stderr) = child.stderr.take() {
        let id = id.clone();
        runtime::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await { if !line.trim().is_empty() { log::warn(&format!("virtual audio {id} publisher: {}", line.trim())); } }
        });
    }
    let status = child.wait().await;
    let (stopping, log_it) = {
        let mut runtimes = runtimes();
        let Some(runtime) = runtimes.iter_mut().find(|runtime| runtime.config.id == id) else { return };
        runtime.publisher = None;
        runtime.published = false;
        let log_it = !runtime.stopping && runtime.last_restart_log.is_none_or(|at| at.elapsed() >= PUBLISHER_RESTART_LOG_INTERVAL);
        if log_it { runtime.last_restart_log = Some(Instant::now()); }
        (runtime.stopping, log_it)
    };
    emit_state();
    if stopping { return; }
    if log_it { log::notice(&format!("virtual audio {id} publisher exited ({}); restarting", status.map_or_else(|error| error.to_string(), |status| status.to_string()))); }
    schedule_restart(&id);
}

#[cfg(test)]
async fn watch_publisher(_id: String, _child: tokio::process::Child) {}

/// TS `setVirtualAudioCableState`: the volume and mute of a cable's sink.
#[allow(dead_code)] // PORT-LINK: only the Tauon-era callers used it; kept with the helper it belongs to
pub async fn set_state(cable_id: &str, volume: f64, muted: bool) -> Result<(), String> {
    sync_definitions();
    let (cable, sink) = runtimes().iter().find(|runtime| runtime.config.id == cable_id).map(|runtime| (runtime.config.clone(), runtime.sink_name.clone())).ok_or_else(|| format!("unknown virtual audio cable: {cable_id}"))?;
    ensure_sink(&cable, &sink).await?;
    pulse::set_sink_volume(&sink, super::normalize_volume(volume)).await?;
    pulse::set_sink_mute(&sink, muted).await
}

/// TS `syncVirtualAudioCableConfiguration`: after the cables changed.
pub async fn sync() {
    sync_definitions();
    cleanup_removed_sinks().await;
    let cables: Vec<(Cable, String)> = runtimes().iter().map(|runtime| (runtime.config.clone(), runtime.sink_name.clone())).collect();
    futures_util::future::join_all(cables.into_iter().map(|(cable, sink)| async move {
        {
            let mut runtimes = runtimes();
            if let Some(runtime) = runtimes.iter_mut().find(|runtime| runtime.config.id == cable.id) {
                if runtime.stopping && runtime.publisher.is_none() { runtime.stopping = false; }
            }
        }
        match ensure_sink(&cable, &sink).await {
            Ok(()) => start_publisher(&cable.id).await,
            Err(error) => log::warn(&format!("synchronizing virtual audio cable {} failed: {error}", cable.id)),
        }
    })).await;
    emit_state();
}

/// TS `initVirtualAudioCable`: the sinks must exist before the audio routing is restored, because
/// alert/tts/music may be linked to a cable just like to a physical output.
pub async fn init() {
    sync_definitions();
    cleanup_removed_sinks().await;
    let cables: Vec<(Cable, String)> = runtimes().iter().map(|runtime| (runtime.config.clone(), runtime.sink_name.clone())).collect();
    futures_util::future::join_all(cables.into_iter().map(|(cable, sink)| async move {
        match ensure_sink(&cable, &sink).await {
            Ok(()) => start_publisher(&cable.id).await,
            Err(error) => log::warn(&format!("initializing virtual audio cable {} failed: {error}", cable.id)),
        }
    })).await;
    emit_state();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_publisher_reads_the_monitor_and_sends_opus_over_rtsp() {
        let args = publisher_args("streambot_virtual_overlay", "rtsp://127.0.0.1:8554/streambot/overlay");
        let joined = args.join(" ");
        assert!(joined.contains("-f pulse -i streambot_virtual_overlay.monitor") && joined.contains("-c:a libopus -b:a 320000"));
        assert!(joined.ends_with("-f rtsp -rtsp_transport tcp rtsp://127.0.0.1:8554/streambot/overlay"));
    }

    #[test]
    fn media_urls_follow_the_prefix() {
        assert_eq!(media_path("Over Lay"), "streambot/over-lay");
        assert_eq!(publish_url("overlay"), "rtsp://127.0.0.1:8554/streambot/overlay");
    }

    /// Enabled cables get a runtime, with the sink created through pactl and nothing spawned.
    #[tokio::test]
    async fn init_creates_the_sink_of_every_enabled_cable() {
        let _serial = crate::audio::test_support::SERIAL.lock().await;
        let fake = crate::audio::test_support::FakePactl::install();
        init().await;
        assert!(fake.calls().iter().any(|call| call.starts_with("load-module module-null-sink sink_name=streambot_virtual_overlay rate=48000 channels=2 ")));
        let state = registry::get().snapshot("notify_virtual_audio_cables").unwrap();
        assert_eq!((state["cables"][0]["cable"].clone(), state["cables"][0]["sink_ready"].clone(), state["cables"][0]["whep"]["path"].clone()), (json!("overlay"), json!(true), json!("/streambot/overlay/whep")));
        runtimes().clear();
        fake.uninstall();
    }
}
