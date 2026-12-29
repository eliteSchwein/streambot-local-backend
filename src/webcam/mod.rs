//! Streams USB webcams (each optionally with microphones) to the cloud (TS WebcamStreamHelper).
//!
//! Every configured camera is its own stream: the cloud hands out a stream key per bot instance and
//! camera plus an SRT publish URL for its MediaMTX relay. Cameras are addressed by their stable udev
//! path (`/dev/v4l/by-id`, or `by-path`), so they keep their settings when `/dev/videoN` changes.
mod blur;
mod control;
pub mod meter;
mod tuning;
pub mod devices;
pub mod encoders;
pub mod hotplug;
pub mod microphones;
pub mod pipeline;
pub mod stream;
pub mod tools;

use crate::{abstracts::api::FnApi, config::integrations, internal::{log, runtime}, macros::js, server::{apis::register, registry}};
use devices::{Accelerators, AudioSource, Device, Roots};
use encoders::{Codec, Encoder, Kind};
use microphones::Microphone;
pub use stream::{sync_streams, Effective, Stream, StreamState};
pub(crate) use blur::run as run_blur_worker;

/// One attempt of `scripts/test_xdna.sh`.
pub(crate) fn test_xdna(args: &[String]) -> anyhow::Result<()> { blur::test_xdna(&blur_root(), args) }
use stream::sync_now;
use serde::Serialize;
use serde_json::{json, Value};
use std::{collections::HashMap, path::PathBuf, sync::{Arc, LazyLock, Mutex, MutexGuard}, time::Duration};

/// Cloud credentials of one camera.
#[derive(Debug, Clone, Default)]
pub struct Credentials { pub publish_url: String, pub viewer_url: String, pub rtsp_url: String, pub publish_rtsp_url: String }

/// "coral" = any free Coral, "coral:usb:1" / "coral:pci:0" = that one.
const ACCELERATOR_SETTINGS: [&str; 6] = ["auto", "cpu", "gpu", "rknn", "xdna", "coral"];

fn valid_accelerator(setting: &str) -> bool {
    if ACCELERATOR_SETTINGS.contains(&setting) { return true; }
    let Some(rest) = setting.strip_prefix("coral:") else { return false };
    let Some((kind, number)) = rest.split_once(':') else { return false };
    matches!(kind, "usb" | "pci") && !number.is_empty() && number.chars().all(|c| c.is_ascii_digit())
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Camera {
    /// Stable id, also the camera id in the cloud (keeps the viewer URL).
    pub id: String,
    pub name: String,
    pub enabled: bool,
    /// Stable device path (`/dev/v4l/by-id/...`, `/dev/v4l/by-path/...`).
    pub device: String,
    pub width: i64,
    pub height: i64,
    pub fps: i64,
    pub bitrate_kbps: i64,
    /// Ids of the microphones it sends.
    pub microphones: Vec<String>,
    pub blur_faces: bool,
    pub blur_plates: bool,
    pub show_detections: bool,
    pub face_accelerator: String,
    pub plate_accelerator: String,
    pub codec: String,
    /// `auto` or an encoder family for `codec`.
    pub encoder: String,
}

impl Camera {
    fn defaults(id: String, name: String, device: String) -> Self {
        Self { id, name, enabled: false, device, width: 1280, height: 720, fps: 30, bitrate_kbps: 2500, microphones: Vec::new(), blur_faces: false, blur_plates: false,
            show_detections: false, face_accelerator: "auto".into(), plate_accelerator: "auto".into(), codec: "h264".into(), encoder: "auto".into() }
    }

    pub fn blur(&self) -> bool { self.blur_faces || self.blur_plates || self.show_detections }

    /// TS `getWebcamIntegration` for one stored camera: the defaults under the stored values, and the
    /// single `accelerator` setting of the first version split into the two per-filter ones.
    fn from_stored(stored: &Value) -> Self {
        let mut camera = Self::defaults(String::new(), String::new(), String::new());
        let text = |key: &str| stored.get(key).filter(|v| !v.is_null()).map(js::to_string);
        let number = |key: &str, fallback: i64| stored.get(key).filter(|v| !v.is_null()).map_or(fallback, |v| { let n = js::to_number(v); if n.is_finite() { n as i64 } else { fallback } });
        let flag = |key: &str, fallback: bool| stored.get(key).map_or(fallback, js::truthy);
        camera.id = text("id").unwrap_or_default();
        camera.name = text("name").unwrap_or_default();
        camera.device = text("device").unwrap_or_default();
        camera.enabled = flag("enabled", false);
        (camera.width, camera.height, camera.fps, camera.bitrate_kbps) = (number("width", 1280), number("height", 720), number("fps", 30), number("bitrate_kbps", 2500));
        camera.microphones = stored["microphones"].as_array().map(|ids| ids.iter().map(js::to_string).collect()).unwrap_or_default();
        (camera.blur_faces, camera.blur_plates, camera.show_detections) = (flag("blur_faces", false), flag("blur_plates", false), flag("show_detections", false));
        if let Some(legacy) = stored.get("accelerator").filter(|v| !v.is_null()) {
            camera.face_accelerator = js::to_string(legacy);
            camera.plate_accelerator = if *legacy == json!("cpu") { "cpu".into() } else { "auto".into() };
        }
        if let Some(value) = text("face_accelerator") { camera.face_accelerator = value; }
        if let Some(value) = text("plate_accelerator") { camera.plate_accelerator = value; }
        camera.codec = text("codec").unwrap_or(camera.codec);
        camera.encoder = match stored.get("encoder").filter(|v| !v.is_null()).map(js::to_string) { Some(encoder) if encoder == "x264" => "software".into(), Some(encoder) => encoder, None => camera.encoder };
        camera
    }
}

/// `Math.max(min, Math.min(max, Math.round(Number(value))))`, the fallback when that is not a number.
fn clamp_int(value: &Value, min: i64, max: i64, fallback: i64) -> i64 {
    let number = js::to_number(value);
    if number.is_finite() { ((number + 0.5).floor() as i64).clamp(min, max) } else { fallback }
}

/// TS `normalizeCamera`: only the given fields change, each one validated.
pub fn normalize_camera(input: &Value, current: &Camera) -> Camera {
    let mut next = current.clone();
    let given = |key: &str| input.get(key);
    let text = |value: &Value| if value.is_null() { String::new() } else { js::to_string(value) };
    if let Some(name) = given("name") { let trimmed: String = text(name).trim().chars().take(64).collect(); if !trimmed.is_empty() { next.name = trimmed; } }
    if let Some(value) = given("enabled") { next.enabled = js::truthy(value); }
    if let Some(value) = given("device") { next.device = text(value); }
    if let Some(value) = given("width") { next.width = clamp_int(value, 160, 3840, current.width) & !1; }
    if let Some(value) = given("height") { next.height = clamp_int(value, 120, 2160, current.height) & !1; }
    if let Some(value) = given("fps") { next.fps = clamp_int(value, 5, 60, current.fps); }
    if let Some(value) = given("bitrate_kbps") { next.bitrate_kbps = clamp_int(value, 300, 20_000, current.bitrate_kbps); }
    if let Some(value) = given("blur_faces") { next.blur_faces = js::truthy(value); }
    if let Some(value) = given("blur_plates") { next.blur_plates = js::truthy(value); }
    if let Some(value) = given("show_detections") { next.show_detections = js::truthy(value); }
    if let Some(value) = given("face_accelerator") { let setting = text(value); next.face_accelerator = if valid_accelerator(&setting) { setting } else { "auto".into() }; }
    if let Some(value) = given("plate_accelerator") { next.plate_accelerator = match value.as_str() { Some(setting @ ("auto" | "gpu" | "xdna" | "cpu")) => setting.to_owned(), _ => "auto".into() }; }
    if let Some(value) = given("codec") { next.codec = value.as_str().and_then(Codec::parse).map_or("h264", Codec::name).to_owned(); }
    if let Some(value) = given("encoder") {
        // "x264" was the software encoder before codecs were selectable.
        let encoder = match value.as_str() { Some("x264") => Some("software"), other => other };
        next.encoder = match encoder { Some("auto") => "auto".to_owned(), Some(other) if Kind::parse(other).is_some() => other.to_owned(), _ => "auto".to_owned() };
    }
    next
}

// --- accelerators ------------------------------------------------------------------------------------------

/// Effective detection hardware per camera and filter. An Edge TPU can only be opened by one process:
/// cameras pinned to a specific Coral get it first, then cameras asking for any Coral, then `auto`
/// cameras (free Coral, else GPU, else Rockchip NPU, else XDNA2, else CPU). Only cameras that blur faces take one.
/// Plates: GPU, AMD NPU or CPU (`auto` = GPU when a GPU runtime is installed, else XDNA2, else CPU).
/// XDNA1 is experimental and never chosen by `auto`. It is slow, so it runs one filter of all cameras: the first in
/// the order of the cameras, faces before plates. The others get `XDNA1_BUSY`, which is the CPU with a warning. AMD's ONNX Runtime has no GPU support and a worker loads only
/// one runtime, so `auto` stays off the GPU when the other filter of the camera is set to the AMD NPU.
pub fn assign_accelerators(cameras: &[Camera], accelerators: &Accelerators) -> HashMap<String, Effective> {
    let corals: Vec<&str> = accelerators.corals.iter().map(|coral| coral.id.as_str()).collect();
    let gpu = accelerators.gpu.runtime.is_some();
    let npu = accelerators.rockchip_npu.is_some();
    let face_blurring: Vec<&Camera> = cameras.iter().filter(|camera| camera.enabled && (camera.blur_faces || camera.show_detections)).collect();
    let mut taken: Vec<&str> = Vec::new();
    let mut face: HashMap<&str, String> = HashMap::new();
    let free_coral = |taken: &[&str]| corals.iter().copied().find(|coral| !taken.contains(coral));
    // Without an NPU or its runtime the worker gets "xdna" and reports why it uses the CPU.
    let xdna = accelerators.xdna.as_ref().filter(|npu| npu.runtime.is_some()).map_or("xdna", |npu| if npu.generation == 1 { "xdna1" } else { "xdna2" });
    let without_gpu = if xdna == "xdna2" { "xdna2" } else { "cpu" };
    let face_fallback = |camera: &Camera| if gpu && camera.plate_accelerator != "xdna" { "gpu" } else if npu { "rknn" } else { without_gpu };

    for camera in &face_blurring {
        let Some(pinned) = camera.face_accelerator.strip_prefix("coral:") else { continue };
        if let Some(coral) = corals.iter().copied().find(|coral| *coral == pinned).filter(|coral| !taken.contains(coral)) { taken.push(coral); face.insert(&camera.id, format!("coral:{coral}")); }
    }
    for camera in &face_blurring {
        if camera.face_accelerator != "coral" || face.contains_key(camera.id.as_str()) { continue; }
        if let Some(coral) = free_coral(&taken) { taken.push(coral); face.insert(&camera.id, format!("coral:{coral}")); }
    }
    for camera in &face_blurring {
        if camera.face_accelerator != "auto" || face.contains_key(camera.id.as_str()) { continue; }
        match free_coral(&taken) {
            Some(coral) => { taken.push(coral); face.insert(&camera.id, format!("coral:{coral}")); }
            None => { face.insert(&camera.id, face_fallback(camera).to_owned()); }
        }
    }

    let mut xdna1_taken = false;
    cameras.iter().map(|camera| {
        // Explicit gpu/rknn/xdna/cpu, or a Coral request that could not be met.
        let setting = camera.face_accelerator.as_str();
        let face_accelerator = face.get(camera.id.as_str()).cloned().unwrap_or_else(|| match setting {
            "gpu" => "gpu".to_owned(),
            "rknn" => "rknn".to_owned(),
            "xdna" => xdna.to_owned(),
            _ if setting.starts_with("coral") || setting == "auto" => face_fallback(camera).to_owned(),
            _ => "cpu".to_owned(),
        });
        let plate = match camera.plate_accelerator.as_str() {
            "gpu" => "gpu",
            "xdna" => xdna,
            "auto" if gpu && setting != "xdna" => "gpu",
            "auto" => without_gpu,
            _ => "cpu",
        };
        let mut effective = Effective { face: face_accelerator, plate };
        let detects = |filter: bool| camera.enabled && (filter || camera.show_detections);
        if effective.face == "xdna1" && detects(camera.blur_faces) && std::mem::replace(&mut xdna1_taken, true) { effective.face = blur::XDNA1_BUSY.into(); }
        if effective.plate == "xdna1" && detects(camera.blur_plates) && std::mem::replace(&mut xdna1_taken, true) { effective.plate = blur::XDNA1_BUSY; }
        (camera.id.clone(), effective)
    }).collect()
}

// --- state ---------------------------------------------------------------------------------------------------

#[derive(Default)]
pub(crate) struct Runtime {
    pub cloud_open: bool,
    pub devices: Vec<Device>,
    pub audio_sources: Vec<AudioSource>,
    pub microphones: Vec<Microphone>,
    pub encoders: Vec<Encoder>,
    /// The startup probe has finished: until then no pipeline can pick an encoder.
    pub encoders_probed: bool,
    pub accelerators: Accelerators,
    pub blur_install: Option<String>,
    /// Downloaded and all bytes while the running step reports them.
    pub blur_progress: Option<(u64, u64)>,
    pub blur_install_error: String,
    pub streams: HashMap<String, Stream>,
}

static RUNTIME: LazyLock<Mutex<Runtime>> = LazyLock::new(|| Mutex::new(Runtime::default()));

/// Short, synchronous access only; never held across an await.
pub(crate) fn runtime_state() -> MutexGuard<'static, Runtime> { RUNTIME.lock().unwrap_or_else(|e| e.into_inner()) }

// --- paths ----------------------------------------------------------------------------------------------------

fn home() -> PathBuf { std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(".")) }

/// Install dir of the privacy blur (the storage overview reads its size).
pub fn blur_root() -> PathBuf { home().join(".local/share/streambot/webcam") }

pub(crate) fn is_blur_installed() -> bool { blur_root().join(".installed").exists() }
/// Installed before the better plate model existed: the installer has to run again.
fn is_blur_update_available() -> bool { is_blur_installed() && !blur_root().join("models/plate_640.onnx").exists() }

pub(crate) fn ffmpeg() -> String {
    crate::config::settings::section("asset_tune")["ffmpeg_bin"].as_str().filter(|bin| !bin.is_empty()).unwrap_or("ffmpeg").to_owned()
}

fn new_id() -> String { format!("{:012x}", rand::random::<u64>() & 0xffff_ffff_ffff) }

// --- settings -------------------------------------------------------------------------------------------------

/// `integrations.json` -> `webcam.cameras`.
pub(crate) async fn cameras() -> Vec<Camera> {
    let stored = integrations::section("webcam").await;
    stored["cameras"].as_array().map(|list| list.iter().map(Camera::from_stored).collect()).unwrap_or_default()
}

pub(crate) async fn write_cameras(cameras: &[Camera]) -> Result<(), String> {
    integrations::update(|document| {
        let section = document.entry("webcam").or_insert_with(|| json!({}));
        if !section.is_object() { *section = json!({}); }
        section["cameras"] = json!(cameras);
        true
    }).await.map(|_| ()).map_err(|error| error.to_string())
}

/// The first version stored one camera directly in `integrations.webcam` with a `/dev/videoN` device.
async fn migrate_legacy_config() {
    let raw = integrations::section("webcam").await;
    let Some(map) = raw.as_object() else { return };
    if map.get("cameras").is_some_and(Value::is_array) || !(map.contains_key("enabled") || map.contains_key("device")) { return; }
    let legacy_device = js::to_string(map.get("device").unwrap_or(&json!("")));
    let device = {
        let state = runtime_state();
        let found = state.devices.iter().find(|entry| entry.node == legacy_device || entry.path == legacy_device).cloned();
        found.or_else(|| if legacy_device.is_empty() { state.devices.first().cloned() } else { None })
    };
    let mut settings = map.clone();
    settings.remove("device");
    let audio_source = settings.remove("audio_source");
    let mut camera = Camera::from_stored(&Value::Object(settings));
    camera.id = new_id();
    camera.name = device.as_ref().map_or_else(|| "Webcam".to_owned(), |device| device.name.clone());
    camera.device = device.map_or(legacy_device, |device| device.path);
    let microphones = microphones::requested(&json!({"audio_source": audio_source})).await;
    camera.microphones = microphones.ok().flatten().unwrap_or_default();
    if write_cameras(&[camera]).await.is_ok() { log::notice("webcam settings migrated to the multi camera format"); }
}

// --- the update for the panels ---------------------------------------------------------------------------------

pub(crate) fn find_device<'a>(devices: &'a [Device], path: &str) -> Option<&'a Device> { devices.iter().find(|device| device.path == path || device.node == path) }

fn media_path_prefix() -> String {
    let prefix = std::env::var("STREAMBOT_MEDIAMTX_PATH_PREFIX").unwrap_or_else(|_| "streambot".into());
    let trimmed = prefix.trim().trim_matches('/').to_owned();
    if trimmed.is_empty() { "streambot".into() } else { trimmed }
}

fn rtsp_base() -> String {
    let url = std::env::var("STREAMBOT_MEDIAMTX_RTSP_URL").ok().filter(|url| !url.is_empty()).unwrap_or_else(|| "rtsp://127.0.0.1:8554".into());
    url.trim_end_matches('/').to_owned()
}

fn webrtc_port() -> u64 { std::env::var("STREAMBOT_MEDIAMTX_WEBRTC_PORT").ok().and_then(|port| port.parse::<u64>().ok()).filter(|port| *port > 0).unwrap_or(8889) }

fn local_media_path(camera_id: &str) -> String {
    let safe: String = camera_id.to_lowercase().chars().fold((String::new(), false), |(mut out, dash), c| {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' { out.push(c); (out, false) } else if dash { (out, true) } else { out.push('-'); (out, true) }
    }).0;
    format!("{}/webcam-{safe}", media_path_prefix())
}

/// Publish URL on this machine.
pub fn local_publish_url(camera_id: &str) -> String { format!("{}/{}", rtsp_base(), local_media_path(camera_id)) }

/// The address other machines reach this one by: the source address of the default route (no packet is sent).
fn lan_host() -> String {
    let route = std::net::UdpSocket::bind("0.0.0.0:0").and_then(|socket| { socket.connect("192.0.2.1:9")?; socket.local_addr() });
    match route { Ok(address) if !address.ip().is_unspecified() && !address.ip().is_loopback() => address.ip().to_string(), _ => std::fs::read_to_string("/proc/sys/kernel/hostname").map(|name| name.trim().to_owned()).unwrap_or_default() }
}

/// Viewer URLs of the local MediaMTX (RTSP for OBS/VLC, WebRTC page + WHEP).
fn local_urls(camera_id: &str, host: &str) -> Value {
    let port = url::Url::parse(&rtsp_base()).ok().map(|url| url.port().map_or_else(|| "554".to_owned(), |port| port.to_string())).unwrap_or_else(|| "8554".into());
    let path = local_media_path(camera_id);
    json!({"rtsp": format!("rtsp://{host}:{port}/{path}"), "webrtc": format!("http://{host}:{}/{path}/", webrtc_port()), "whep": format!("http://{host}:{}/{path}/whep", webrtc_port())})
}

fn username() -> String { std::env::var("USER").or_else(|_| std::env::var("LOGNAME")).unwrap_or_default() }

/// TS `getWebcamUpdate`.
pub async fn webcam_update() -> Value {
    let cameras = cameras().await;
    let microphones = microphones::all().await;
    let host = lan_host();
    let (blur_installed, update_available) = (is_blur_installed(), is_blur_update_available());
    let state = runtime_state();
    let items: Vec<Value> = cameras.iter().map(|camera| {
        let stream = state.streams.get(&camera.id);
        let mut item = json!(camera);
        let extra = json!({
            "state": stream.map_or(if camera.enabled { "starting" } else { "disabled" }, |stream| stream.state.name()),
            "error": stream.map_or("", |stream| stream.error.as_str()),
            "viewer_url": stream.and_then(|stream| stream.credentials.as_ref()).map_or("", |credentials| credentials.viewer_url.as_str()),
            "rtsp_url": stream.and_then(|stream| stream.credentials.as_ref()).map_or("", |credentials| credentials.rtsp_url.as_str()),
            // The running pipeline publishes to the cloud / why it does not.
            "cloud_streaming": stream.is_some_and(|stream| stream.pipeline.is_some() && stream.cloud_output),
            "cloud_error": stream.map_or("", |stream| stream.cloud_error.as_str()),
            "local_urls": local_urls(&camera.id, &host),
            // Label of the encoder the running pipeline uses; `encoder` stays the saved setting.
            "encoder_in_use": stream.map_or("", |stream| stream.encoder.as_str()),
            "accelerator_in_use": stream.filter(|stream| stream.pipeline.is_some()).map_or(Value::Null, |stream| json!(stream.accelerator)),
            "worker": stream.map_or(json!({}), |stream| Value::Object(stream.worker.clone())),
            "device_present": find_device(&state.devices, &camera.device).is_some(),
            // What clients read before microphones had their own list.
            "audio_source": camera.microphones.first().and_then(|id| microphones.iter().find(|microphone| &microphone.id == id)).map_or("", |microphone| microphone.source.as_str()),
        });
        if let (Some(target), Some(extra)) = (item.as_object_mut(), extra.as_object()) { target.extend(extra.clone()); }
        item
    }).collect();
    let coral_udev_command = if state.accelerators.corals.iter().any(|coral| !coral.accessible) {
        let script = crate::update::install_script("install_coral_udev.sh").map_or_else(|_| "scripts/install_coral_udev.sh".to_owned(), |path| path.to_string_lossy().into_owned());
        format!("sudo bash {script} {}", username())
    } else { String::new() };
    json!({
        "cloud_connected": state.cloud_open,
        "cameras": items,
        "devices": state.devices,
        "audio_sources": state.audio_sources,
        "microphones": microphones.iter().map(|microphone| {
            let mut item = json!(microphone);
            item["device_present"] = json!(microphones::is_present(microphone, &state.audio_sources));
            item
        }).collect::<Vec<_>>(),
        "encoders": state.encoders.iter().map(|encoder| json!({"kind": encoder.kind, "codec": encoder.codec, "label": encoder.label})).collect::<Vec<_>>(),
        "accelerators": state.accelerators,
        "blur_installed": blur_installed,
        "blur_update_available": update_available,
        "blur_install": state.blur_install.as_ref().map_or(Value::Null, |stage| json!({"stage": stage, "progress": state.blur_progress.map(|(done, total)| json!({"done": done, "total": total}))})),
        "blur_install_error": state.blur_install_error,
        // One-time root command when a Coral is connected but not accessible.
        "coral_udev_command": coral_udev_command,
    })
}

pub fn emit_update() { runtime::spawn(async { registry::notify("notify_webcam_update", webcam_update().await); }); }

// --- hardware -----------------------------------------------------------------------------------------------------

async fn refresh_devices() {
    let roots = Roots::real();
    let (devices, audio_sources) = tokio::join!(devices::list_webcams(&roots), devices::list_audio_sources());
    let accelerators = devices::detect_accelerators(&roots, &blur_root());
    let mut state = runtime_state();
    state.devices = devices;
    state.audio_sources = audio_sources;
    state.accelerators = accelerators;
}

fn describe_devices() -> String {
    let names: Vec<String> = runtime_state().devices.iter().map(|device| device.name.clone()).collect();
    if names.is_empty() { "none".into() } else { names.join(", ") }
}

static REFRESHING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static REFRESH_PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Re-scans cameras, accelerators and microphones; one scan at a time, a burst of events causes one more.
async fn refresh_after_hotplug() {
    use std::sync::atomic::Ordering::SeqCst;
    let Ok(_running) = REFRESHING.try_lock() else { REFRESH_PENDING.store(true, SeqCst); return };
    loop {
        REFRESH_PENDING.store(false, SeqCst);
        let before = describe_devices();
        refresh_devices().await;
        if describe_devices() != before { log::regular(&format!("webcam devices changed: {}", describe_devices())); }
        sync_streams();
        if !REFRESH_PENDING.load(SeqCst) { return; }
    }
}

async fn refresh_audio_sources() {
    let sources = devices::list_audio_sources().await;
    let changed = std::mem::replace(&mut runtime_state().audio_sources, sources.clone()) != sources;
    // Streams leave out a microphone that is gone, and take it back.
    if changed { sync_now().await; }
}

/// One plug-in produces a burst of udev events; udev has created the by-id/by-path links when they end.
const HOTPLUG_DEBOUNCE: Duration = Duration::from_millis(700);
/// The sound server can move the stream of a missing microphone to another one, which nobody chose to send.
const AUDIO_DEBOUNCE: Duration = Duration::from_millis(100);
static HOTPLUG_TIMERS: Mutex<[Option<tokio::task::AbortHandle>; 2]> = Mutex::new([None, None]);

fn handle_hardware_change(change: hotplug::Change) {
    let slot = if change == hotplug::Change::Devices { 0 } else { 1 };
    let task = runtime::spawn(async move {
        tokio::time::sleep(if slot == 0 { HOTPLUG_DEBOUNCE } else { AUDIO_DEBOUNCE }).await;
        if slot == 0 { refresh_after_hotplug().await; } else { refresh_audio_sources().await; }
    });
    if let Some(previous) = HOTPLUG_TIMERS.lock().unwrap_or_else(|e| e.into_inner())[slot].replace(task.abort_handle()) { previous.abort(); }
}

static MONITOR: Mutex<Option<Arc<hotplug::Monitor>>> = Mutex::new(None);

// --- actions --------------------------------------------------------------------------------------------------------

/// Another camera pinned to the same specific Coral.
fn coral_conflict<'a>(cameras: &'a [Camera], camera: &Camera) -> Option<&'a Camera> {
    if !camera.face_accelerator.starts_with("coral:") { return None; }
    cameras.iter().find(|other| other.id != camera.id && other.face_accelerator == camera.face_accelerator)
}

pub async fn add_camera(input: &Value) -> Result<Value, String> {
    microphones::migrate().await;
    let mut cameras = cameras().await;
    let device = {
        let state = runtime_state();
        match input.get("device").filter(|value| js::truthy(value)) {
            Some(path) => find_device(&state.devices, &js::to_string(path)).cloned(),
            None => state.devices.iter().find(|entry| !cameras.iter().any(|camera| camera.device == entry.path)).cloned(),
        }
    };
    let name = device.as_ref().map(|device| device.name.split(':').next().unwrap_or_default().trim().to_owned()).filter(|name| !name.is_empty()).unwrap_or_else(|| format!("Webcam {}", cameras.len() + 1));
    let mut camera = normalize_camera(input, &Camera::defaults(new_id(), name, device.map(|device| device.path).unwrap_or_default()));
    if let Some(ids) = microphones::requested(input).await? { camera.microphones = ids; }
    if coral_conflict(&cameras, &camera).is_some() { camera.face_accelerator = "auto".into(); }
    cameras.push(camera);
    write_cameras(&cameras).await?;
    sync_now().await;
    Ok(webcam_update().await)
}

pub async fn update_camera(input: &Value) -> Result<Value, String> {
    microphones::migrate().await;
    let mut cameras = cameras().await;
    let id = input.get("id").map(js::to_string).unwrap_or_default();
    let Some(index) = cameras.iter().position(|camera| camera.id == id) else { return Err("unknown camera".into()) };
    let mut next = normalize_camera(input, &cameras[index]);
    if let Some(ids) = microphones::requested(input).await? { next.microphones = ids; }
    if let Some(conflict) = coral_conflict(&cameras, &next) { return Err(format!("this Coral can only be used by one camera and is already set for \"{}\"", conflict.name)); }
    cameras[index] = next.clone();
    write_cameras(&cameras).await?;
    // A user action clears a previous error, so the camera is retried.
    if let Some(stream) = runtime_state().streams.get_mut(&next.id).filter(|stream| stream.state == StreamState::Error && stream.pipeline.is_none()) { stream.state = StreamState::Starting; stream.restart_attempt = 0; }
    sync_now().await;
    Ok(webcam_update().await)
}

pub async fn remove_camera(id: &str) -> Result<Value, String> {
    microphones::migrate().await;
    let mut cameras = cameras().await;
    if !cameras.iter().any(|camera| camera.id == id) { return Err("unknown camera".into()); }
    cameras.retain(|camera| camera.id != id);
    write_cameras(&cameras).await?;
    stream::drop_stream(id);
    // The cloud deletes the camera's stream key, its viewer link is gone.
    crate::cloud::send_raw(json!({"type": "webcam_camera_removed", "camera_id": id}));
    sync_now().await;
    Ok(webcam_update().await)
}

/// After a change of the microphones: running streams get new volumes at once, other changes restart them.
async fn microphones_changed(result: Result<(), String>) -> Result<Value, String> {
    result?;
    microphones::reload().await;
    sync_now().await;
    Ok(webcam_update().await)
}

static INSTALLING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `Step: <text>` lines of the installer script.
fn install_step(line: &str) -> Option<String> {
    let rest = line.strip_prefix("Step:")?.trim();
    (!rest.is_empty()).then(|| rest.to_owned())
}

/// `Progress: <bytes> <all bytes>` lines of the installer script.
fn install_progress(line: &str) -> Option<(u64, u64)> {
    let (done, total) = line.strip_prefix("Progress:")?.trim().split_once(' ')?;
    let (done, total) = (done.parse::<u64>().ok()?, total.parse::<u64>().ok()?);
    (total > 0).then(|| (done.min(total), total))
}

/// The environment of the installer. The AMD NPU runtime is only installed when the user accepted AMD's license.
fn install_environment<'a>(root: &'a str, options: &Value) -> Vec<(&'a str, &'a str)> {
    let mut environment = vec![("WEBCAM_BLUR_ROOT", root)];
    if options["accept_xdna_eula"] == json!(true) { environment.push(("WEBCAM_XDNA_ACCEPT_EULA", "yes")); }
    environment
}

/// Starts the blur installer; the answer is the update right away, the installation goes on in the background.
/// `accept_xdna_eula: true` also installs the runtime of an AMD NPU.
pub async fn install_blur(options: Value) -> Result<Value, String> {
    use std::sync::atomic::Ordering::SeqCst;
    if INSTALLING.swap(true, SeqCst) { return Ok(webcam_update().await); }
    let script = match crate::update::install_script("install_webcam_blur.sh") {
        Ok(script) => script,
        Err(error) => {
            INSTALLING.store(false, SeqCst);
            return Err(error);
        }
    };
    {
        let mut state = runtime_state();
        state.blur_install = Some("preparing".into());
        state.blur_progress = None;
        state.blur_install_error.clear();
    }
    emit_update();
    runtime::spawn(async move {
        let on_line: crate::update::runner::LineCallback = Arc::new(|line, _| {
            if let Some(step) = install_step(line) {
                { let mut state = runtime_state(); state.blur_install = Some(step); state.blur_progress = None; }
                emit_update();
            } else if let Some(progress) = install_progress(line) {
                runtime_state().blur_progress = Some(progress);
                emit_update();
            } else { log::regular(&format!("webcam blur install: {line}")); }
        });
        let root = blur_root().to_string_lossy().into_owned();
        let result = crate::update::runner::run_streaming("bash", &[&script.to_string_lossy()], None,
            &install_environment(&root, &options), on_line).await;
        match result {
            Ok(_) => {
                log::success("webcam privacy blur installed");
                // The installer may have added a GPU or NPU runtime.
                refresh_devices().await;
                // Cameras that were blocked by the missing blur retry now.
                for stream in runtime_state().streams.values_mut().filter(|stream| stream.state == StreamState::Error && stream.pipeline.is_none()) { stream.state = StreamState::Starting; }
                sync_streams();
            }
            Err(error) => {
                let last = error.lines().last().unwrap_or_default().to_owned();
                log::warn(&format!("webcam blur install failed: {last}"));
                runtime_state().blur_install_error = last;
            }
        }
        INSTALLING.store(false, SeqCst);
        { let mut state = runtime_state(); state.blur_install = None; state.blur_progress = None; }
        emit_update();
        crate::system::storage::emit_update();
    });
    Ok(webcam_update().await)
}

/// Deletes the privacy blur install (Python env, models, GPU/Coral runtimes). Cameras with blur enabled stop
/// streaming until it is installed again, so nothing is sent unblurred. The system-wide Coral udev rule is kept.
pub async fn remove_blur() -> Result<Value, String> {
    if INSTALLING.load(std::sync::atomic::Ordering::SeqCst) { return Err("the privacy blur is being installed".into()); }
    let root = blur_root();
    if root.exists() { std::fs::remove_dir_all(&root).map_err(|error| error.to_string())?; }
    log::success(&format!("webcam privacy blur removed from {}", root.display()));
    // The GPU runtime marker is gone, and blur cameras must stop (fail closed).
    let accelerators = devices::detect_accelerators(&Roots::real(), &root);
    runtime_state().accelerators = accelerators;
    sync_streams();
    crate::system::storage::emit_update();
    Ok(webcam_update().await)
}

/// Startup: detect the hardware (the encoder probe runs behind it), watch for changes.
pub async fn init() {
    refresh_devices().await;
    migrate_legacy_config().await;
    microphones::migrate().await;
    runtime_state().cloud_open = crate::cloud::is_open();
    sync_streams();
    // About a dozen ffmpeg runs of up to 20 s each: the panels get the encoders when they are known.
    runtime::spawn(async {
        let found = encoders::available(&ffmpeg()).await;
        { let mut state = runtime_state(); state.encoders = found; state.encoders_probed = true; }
        sync_streams();
    });
    let monitor = Arc::new(hotplug::Monitor::new());
    monitor.start(handle_hardware_change);
    *MONITOR.lock().unwrap_or_else(|e| e.into_inner()) = Some(monitor);
}

pub async fn shutdown() {
    if let Some(monitor) = MONITOR.lock().unwrap_or_else(|e| e.into_inner()).take() { monitor.stop(); }
    for timer in HOTPLUG_TIMERS.lock().unwrap_or_else(|e| e.into_inner()).iter_mut() { if let Some(task) = timer.take() { task.abort(); } }
    stream::shutdown_streams().await;
}

/// `data ?? {}`
fn object(data: Value) -> Value { if data.is_null() { json!({}) } else { data } }

pub fn register_apis() -> Result<(), String> {
    fn answer(result: Result<Value, String>, method: &str) -> Value { result.unwrap_or_else(|message| json!({"error": if message.is_empty() { format!("{method} failed") } else { message }})) }
    register(FnApi::get("webcam", "webcam_get", |_| async { webcam_update().await }))?;
    register(FnApi::post("webcam/camera/add", "webcam_camera_add", |data| async move { answer(add_camera(&object(data)).await, "webcam_camera_add") }))?;
    register(FnApi::post("webcam/camera/update", "webcam_camera_update", |data| async move { answer(update_camera(&object(data)).await, "webcam_camera_update") }))?;
    register(FnApi::post("webcam/camera/remove", "webcam_camera_remove", |data| async move { answer(remove_camera(&data.get("id").map(js::to_string).unwrap_or_default()).await, "webcam_camera_remove") }))?;
    register(FnApi::post("webcam/microphone/add", "webcam_microphone_add", |data| async move { answer(microphones_changed(microphones::add(&object(data)).await).await, "webcam_microphone_add") }))?;
    register(FnApi::post("webcam/microphone/update", "webcam_microphone_update", |data| async move { answer(microphones_changed(microphones::update(&object(data)).await).await, "webcam_microphone_update") }))?;
    register(FnApi::post("webcam/microphone/remove", "webcam_microphone_remove", |data| async move { answer(microphones_changed(microphones::remove(&data.get("id").map(js::to_string).unwrap_or_default()).await).await, "webcam_microphone_remove") }))?;
    register(FnApi::post("webcam/blur/install", "webcam_install_blur", |data| async move { answer(install_blur(object(data)).await, "webcam_install_blur") }))?;
    register(FnApi::post("webcam/blur/remove", "webcam_remove_blur", |_| async { answer(remove_blur().await, "webcam_remove_blur") }))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use devices::{Coral, Gpu, Xdna};

    fn camera(id: &str) -> Camera { Camera { enabled: true, blur_faces: true, ..Camera::defaults(id.into(), id.into(), format!("/dev/{id}")) } }
    fn corals(ids: &[&str]) -> Accelerators { Accelerators { corals: ids.iter().map(|id| Coral { id: (*id).into(), kind: "usb", node: String::new(), accessible: true }).collect(), ..Accelerators::default() } }

    #[test]
    fn download_progress_is_read_from_the_installer_output() {
        assert_eq!(install_progress("Progress: 512 2048"), Some((512, 2048)));
        assert_eq!(install_progress("Progress: 4096 2048"), Some((2048, 2048)), "a file can be larger than expected");
        for line in ["Progress: 5", "Progress: 0 0", "Progress: a 10", "Step: models"] { assert_eq!(install_progress(line), None, "{line}"); }
    }

    #[test]
    fn the_npu_runtime_is_only_installed_with_an_accepted_license() {
        let plain = vec![("WEBCAM_BLUR_ROOT", "/blur")];
        for options in [json!({}), json!({"accept_xdna_eula": false}), json!({"accept_xdna_eula": "yes"})] { assert_eq!(install_environment("/blur", &options), plain); }
        assert_eq!(install_environment("/blur", &json!({"accept_xdna_eula": true})), [("WEBCAM_BLUR_ROOT", "/blur"), ("WEBCAM_XDNA_ACCEPT_EULA", "yes")]);
    }

    #[test]
    fn auto_takes_xdna2_but_xdna1_only_by_hand() {
        let with = |generation: u8, runtime: Option<&str>, gpu: bool| Accelerators {
            xdna: Some(Xdna { generation, node: String::new(), accessible: true, runtime: runtime.map(str::to_owned), error: None }),
            gpu: Gpu { vendor: None, runtime: gpu.then(|| "rocm".to_owned()) }, ..Accelerators::default()
        };
        let assigned = |face: &str, plate: &str, accelerators: &Accelerators| {
            let mut camera = camera("x");
            (camera.face_accelerator, camera.plate_accelerator) = (face.into(), plate.into());
            let result = assign_accelerators(&[camera], accelerators);
            (result["x"].face.clone(), result["x"].plate)
        };
        let is = |face: &str, plate: &'static str| (face.to_owned(), plate);
        assert_eq!(assigned("auto", "auto", &with(2, Some("1.9.0"), false)), is("xdna2", "xdna2"));
        assert_eq!(assigned("auto", "auto", &with(1, Some("1.9.0"), false)), is("cpu", "cpu"));
        assert_eq!(assigned("auto", "auto", &with(2, None, false)), is("cpu", "cpu"), "no runtime installed");
        assert_eq!(assigned("xdna", "xdna", &with(2, None, false)), is("xdna", "xdna"), "the worker reports the missing runtime");
        assert_eq!(assigned("xdna", "cpu", &Accelerators::default()), is("xdna", "cpu"));
        // One worker has one ONNX Runtime: the GPU is only for cameras that do not ask for the NPU.
        assert_eq!(assigned("auto", "auto", &with(2, Some("1.9.0"), true)), is("gpu", "gpu"));
        assert_eq!(assigned("xdna", "auto", &with(1, Some("1.9.0"), true)), is("xdna1", "cpu"));
        assert_eq!(assigned("auto", "xdna", &with(2, Some("1.9.0"), true)), is("xdna2", "xdna2"));
        let set = normalize_camera(&json!({"face_accelerator": "xdna", "plate_accelerator": "xdna"}), &camera("x"));
        assert_eq!((set.face_accelerator.as_str(), set.plate_accelerator.as_str()), ("xdna", "xdna"));
    }

    #[test]
    fn xdna1_runs_one_filter_of_all_cameras() {
        let npu = |generation| Accelerators { xdna: Some(Xdna { generation, node: String::new(), accessible: true, runtime: Some("1.9.0".into()), error: None }), ..Accelerators::default() };
        let on_npu = |id: &str, faces: bool, plates: bool| Camera { blur_faces: faces, blur_plates: plates, face_accelerator: "xdna".into(), plate_accelerator: "xdna".into(), ..camera(id) };
        let assigned = |cameras: &[Camera], generation| {
            let result = assign_accelerators(cameras, &npu(generation));
            cameras.iter().map(|camera| (result[&camera.id].face.clone(), result[&camera.id].plate)).collect::<Vec<_>>()
        };
        let is = |face: &str, plate: &'static str| (face.to_owned(), plate);
        const BUSY: &str = blur::XDNA1_BUSY;
        assert_eq!(assigned(&[on_npu("a", true, true)], 1), [is("xdna1", BUSY)]);
        assert_eq!(assigned(&[on_npu("a", true, false), on_npu("b", true, true)], 1), [is("xdna1", "xdna1"), is(BUSY, BUSY)]);
        // A filter that is off does not take the NPU, and neither does a camera that is off.
        assert_eq!(assigned(&[on_npu("a", false, true)], 1), [is("xdna1", "xdna1")]);
        let off = Camera { enabled: false, ..on_npu("a", true, true) };
        assert_eq!(assigned(&[off, on_npu("b", false, true), on_npu("c", true, false)], 1)[1..], [is("xdna1", "xdna1"), is(BUSY, "xdna1")]);
        let marked = Camera { show_detections: true, ..on_npu("a", false, false) };
        assert_eq!(assigned(&[marked], 1), [is("xdna1", BUSY)]);
        assert_eq!(assigned(&[on_npu("a", true, true), on_npu("b", true, true)], 2), [is("xdna2", "xdna2"), is("xdna2", "xdna2")]);
    }

    #[test]
    fn a_coral_serves_one_camera_pinned_first_then_any_then_auto() {
        let mut pinned = camera("pinned");
        pinned.face_accelerator = "coral:usb:1".into();
        let mut any = camera("any");
        any.face_accelerator = "coral".into();
        let auto = camera("auto");
        let mut disabled = camera("disabled");
        disabled.enabled = false;
        let result = assign_accelerators(&[auto.clone(), any.clone(), pinned.clone(), disabled.clone()], &corals(&["usb:0", "usb:1"]));
        assert_eq!(result["pinned"].face, "coral:usb:1");
        assert_eq!(result["any"].face, "coral:usb:0");
        assert_eq!(result["auto"].face, "cpu", "no Coral is left for the auto camera");
        assert_eq!(result["disabled"].face, "cpu", "a camera that is off takes nothing");
        let with_gpu = Accelerators { gpu: Gpu { vendor: Some("nvidia"), runtime: Some("cuda".into()) }, ..corals(&["usb:0"]) };
        let result = assign_accelerators(&[auto, any, pinned], &with_gpu);
        assert_eq!((result["auto"].face.as_str(), result["auto"].plate, result["any"].face.as_str(), result["pinned"].face.as_str()), ("gpu", "gpu", "coral:usb:0", "gpu"), "{result:?}");
        let npu = Accelerators { rockchip_npu: Some("rk3588".into()), ..Accelerators::default() };
        assert_eq!(assign_accelerators(&[camera("x")], &npu)["x"].face, "rknn");
        let mut no_blur = camera("y");
        no_blur.blur_faces = false;
        no_blur.plate_accelerator = "gpu".into();
        assert_eq!((assign_accelerators(&[no_blur], &Accelerators::default())["y"].plate, assign_accelerators(&[camera("z")], &Accelerators::default())["z"].plate), ("gpu", "cpu"));
    }

    #[test]
    fn settings_are_clamped_validated_and_only_changed_when_given() {
        let current = Camera::defaults("id1".into(), "Cam".into(), "/dev/v4l/by-id/x".into());
        let changed = normalize_camera(&json!({"width": 1921, "height": "9999", "fps": 2, "bitrate_kbps": 99999.5, "name": "  A very long name ".repeat(10), "enabled": 1, "codec": "vp9", "encoder": "x264",
            "face_accelerator": "coral:usb:2", "plate_accelerator": "npu", "blur_faces": "yes"}), &current);
        assert_eq!((changed.width, changed.height, changed.fps, changed.bitrate_kbps), (1920, 2160, 5, 20_000));
        assert_eq!((changed.name.chars().count(), changed.enabled, changed.codec.as_str(), changed.encoder.as_str()), (64, true, "h264", "software"));
        assert_eq!((changed.face_accelerator.as_str(), changed.plate_accelerator.as_str(), changed.blur_faces), ("coral:usb:2", "auto", true));
        assert_eq!(normalize_camera(&json!({"face_accelerator": "tpu", "name": "  ", "width": "x"}), &current), Camera { face_accelerator: "auto".into(), ..current.clone() });
        assert_eq!(normalize_camera(&json!({}), &current), current);
        assert_eq!(normalize_camera(&json!({"encoder": "nvenc", "codec": "av1"}), &current).codec, "av1");
        assert!(valid_accelerator("coral:pci:0") && !valid_accelerator("coral:usb") && !valid_accelerator("coral:usb:x") && valid_accelerator("rknn"));
    }

    #[test]
    fn stored_cameras_get_defaults_and_the_legacy_accelerator_is_split() {
        let camera = Camera::from_stored(&json!({"id": "a", "name": "N", "device": "/dev/video0", "enabled": true, "accelerator": "coral:usb:0", "encoder": "x264", "fps": "25", "extra": 1}));
        assert_eq!((camera.face_accelerator.as_str(), camera.plate_accelerator.as_str(), camera.encoder.as_str(), camera.fps, camera.width, camera.bitrate_kbps), ("coral:usb:0", "auto", "software", 25, 1280, 2500));
        assert_eq!(Camera::from_stored(&json!({"accelerator": "cpu"})).plate_accelerator, "cpu");
        assert_eq!(Camera::from_stored(&json!({"accelerator": "cpu", "face_accelerator": "gpu"})).face_accelerator, "gpu", "stored per-filter settings win");
    }

    #[test]
    fn local_urls_follow_the_mediamtx_layout() {
        assert_eq!(local_media_path("AB 12/x"), "streambot/webcam-ab-12-x");
        assert_eq!(local_publish_url("c1"), "rtsp://127.0.0.1:8554/streambot/webcam-c1");
        let urls = local_urls("c1", "10.0.0.5");
        assert_eq!((urls["rtsp"].clone(), urls["webrtc"].clone(), urls["whep"].clone()), (json!("rtsp://10.0.0.5:8554/streambot/webcam-c1"), json!("http://10.0.0.5:8889/streambot/webcam-c1/"), json!("http://10.0.0.5:8889/streambot/webcam-c1/whep")));
    }

    /// The document and the global runtime are shared: the tests that use them run one after the other.
    use crate::config::integrations::TEST_SERIAL as SERIAL;

    struct Sandbox(PathBuf);
    impl Sandbox {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("streambot-webcam-doc-{}.json", uuid::Uuid::new_v4()));
            *integrations::TEST_PATH.lock().unwrap() = Some(path.clone());
            *runtime_state() = Runtime::default();
            Self(path)
        }
    }
    impl Drop for Sandbox { fn drop(&mut self) { *integrations::TEST_PATH.lock().unwrap() = None; *runtime_state() = Runtime::default(); let _ = std::fs::remove_file(&self.0); } }

    fn device(path: &str, name: &str) -> Device { Device { path: path.into(), node: "/dev/video0".into(), stable: "by-id", name: name.into(), formats: Vec::new() } }

    #[tokio::test]
    async fn cameras_are_added_updated_and_reported_to_the_panels() {
        let _serial = SERIAL.lock().await;
        let sandbox = Sandbox::new();
        runtime_state().devices = vec![device("/dev/v4l/by-id/cam-a", "Logitech C920: Logitech C920"), device("/dev/v4l/by-id/cam-b", "Other")];
        let first = add_camera(&json!({"fps": 24})).await.unwrap();
        assert_eq!((first["cameras"][0]["name"].clone(), first["cameras"][0]["device"].clone(), first["cameras"][0]["fps"].clone(), first["cameras"][0]["state"].clone(), first["cameras"][0]["device_present"].clone()), (json!("Logitech C920"), json!("/dev/v4l/by-id/cam-a"), json!(24), json!("disabled"), json!(true)));
        let second = add_camera(&json!({})).await.unwrap();
        assert_eq!(second["cameras"][1]["device"], "/dev/v4l/by-id/cam-b", "the next free camera is taken");
        let third = add_camera(&json!({"device": "/dev/gone"})).await.unwrap();
        assert_eq!((third["cameras"][2]["name"].clone(), third["cameras"][2]["device_present"].clone()), (json!("Webcam 3"), json!(false)));
        let id = third["cameras"][0]["id"].as_str().unwrap().to_owned();
        assert_eq!(id.len(), 12);
        let updated = update_camera(&json!({"id": id, "face_accelerator": "coral:usb:0"})).await.unwrap();
        assert_eq!(updated["cameras"][0]["face_accelerator"], "coral:usb:0");
        let unplugged = third["cameras"][2]["id"].as_str().unwrap();
        let enabled = update_camera(&json!({"id": unplugged, "enabled": true})).await.unwrap();
        assert_eq!((enabled["cameras"][2]["enabled"].clone(), enabled["cameras"][2]["state"].clone()), (json!(true), json!("waiting_for_device")), "the answer has the state after the change");
        let other = third["cameras"][1]["id"].as_str().unwrap();
        assert_eq!(update_camera(&json!({"id": other, "face_accelerator": "coral:usb:0"})).await.unwrap_err(), "this Coral can only be used by one camera and is already set for \"Logitech C920\"");
        assert_eq!(update_camera(&json!({"id": "nope"})).await.unwrap_err(), "unknown camera");
        let payload = webcam_update().await;
        for key in ["cloud_connected", "cameras", "devices", "audio_sources", "microphones", "encoders", "accelerators", "blur_installed", "blur_update_available", "blur_install", "blur_install_error", "coral_udev_command"] { assert!(payload.get(key).is_some(), "{key}"); }
        assert_eq!((payload["blur_install"].clone(), payload["coral_udev_command"].clone()), (Value::Null, json!("")));
        let stored: Value = serde_json::from_str(&std::fs::read_to_string(&sandbox.0).unwrap()).unwrap();
        assert_eq!(stored["webcam"]["cameras"].as_array().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn microphones_have_their_own_list_and_are_attached_to_cameras() {
        let _serial = SERIAL.lock().await;
        let sandbox = Sandbox::new();
        let source = |name: &str, description: &str| AudioSource { name: name.into(), description: description.into() };
        runtime_state().audio_sources = vec![source("usb", "USB Mic"), source("line", "Line In")];
        // Two cameras of the version with one microphone per camera, both with the same one.
        std::fs::write(&sandbox.0, json!({"webcam": {"cameras": [{"id": "a", "name": "A", "audio_source": "usb"}, {"id": "b", "name": "B", "audio_source": "usb"}, {"id": "c", "name": "C", "audio_source": ""}]}}).to_string()).unwrap();
        let updated = update_camera(&json!({"id": "a", "fps": 25})).await.unwrap();
        let microphone = updated["microphones"][0].clone();
        assert_eq!((updated["microphones"].as_array().unwrap().len(), &microphone["name"], &microphone["volume"], &microphone["device_present"]), (1, &json!("USB Mic"), &json!(100), &json!(true)));
        assert_eq!((&updated["cameras"][0]["microphones"], &updated["cameras"][1]["microphones"], &updated["cameras"][2]["microphones"]), (&json!([microphone["id"]]), &json!([microphone["id"]]), &json!([])));
        assert_eq!(updated["cameras"][1]["audio_source"], "usb");

        let added = microphones_changed(microphones::add(&json!({})).await).await.unwrap();
        assert_eq!((&added["microphones"][1]["name"], &added["microphones"][1]["source"]), (&json!("Line In"), &json!("line")), "the next free one");
        let (first, second) = (microphone["id"].as_str().unwrap(), added["microphones"][1]["id"].as_str().unwrap());
        let both = update_camera(&json!({"id": "a", "microphones": [first, second, first]})).await.unwrap();
        assert_eq!(both["cameras"][0]["microphones"], json!([first, second]));
        assert_eq!(update_camera(&json!({"id": "a", "microphones": ["nope"]})).await.unwrap_err(), "unknown microphone");
        let muted = microphones_changed(microphones::update(&json!({"id": second, "muted": true, "volume": 150})).await).await.unwrap();
        assert_eq!((&muted["microphones"][1]["muted"], &muted["microphones"][1]["volume"], &muted["microphones"][0]["muted"]), (&json!(true), &json!(150), &json!(false)));
        assert!(runtime_state().microphones[1].muted, "running streams take it from here");

        // Clients from before still set the source of one microphone.
        let old = update_camera(&json!({"id": "b", "audio_source": "line"})).await.unwrap();
        assert_eq!((&old["cameras"][1]["microphones"], old["microphones"].as_array().unwrap().len()), (&json!([second]), 2));
        assert_eq!(update_camera(&json!({"id": "b", "audio_source": ""})).await.unwrap()["cameras"][1]["microphones"], json!([]));

        let removed = microphones_changed(microphones::remove(first).await).await.unwrap();
        assert_eq!((&removed["cameras"][0]["microphones"], removed["microphones"].as_array().unwrap().len()), (&json!([second]), 1));
        assert_eq!(microphones_changed(microphones::remove(first).await).await.unwrap_err(), "unknown microphone");
        let stored: Value = serde_json::from_str(&std::fs::read_to_string(&sandbox.0).unwrap()).unwrap();
        assert!(stored["webcam"]["cameras"].as_array().unwrap().iter().all(|camera| camera.get("audio_source").is_none()));
    }

    #[tokio::test]
    async fn the_first_single_camera_format_is_migrated() {
        let _serial = SERIAL.lock().await;
        let sandbox = Sandbox::new();
        std::fs::write(&sandbox.0, json!({"twitch": {"keep": true}, "webcam": {"enabled": true, "device": "/dev/video0", "fps": 20, "audio_source": "usb"}}).to_string()).unwrap();
        runtime_state().devices = vec![device("/dev/v4l/by-id/cam-a", "Cam A")];
        migrate_legacy_config().await;
        let stored: Value = serde_json::from_str(&std::fs::read_to_string(&sandbox.0).unwrap()).unwrap();
        let migrated = &stored["webcam"]["cameras"][0];
        assert_eq!((migrated["name"].clone(), migrated["device"].clone(), migrated["fps"].clone(), migrated["enabled"].clone()), (json!("Cam A"), json!("/dev/v4l/by-id/cam-a"), json!(20), json!(true)));
        assert_eq!((&migrated["microphones"][0], &stored["webcam"]["microphones"][0]["source"]), (&stored["webcam"]["microphones"][0]["id"], &json!("usb")));
        assert_eq!(stored["twitch"], json!({"keep": true}));
        migrate_legacy_config().await;
        assert_eq!(serde_json::from_str::<Value>(&std::fs::read_to_string(&sandbox.0).unwrap()).unwrap()["webcam"]["cameras"].as_array().unwrap().len(), 1, "an already migrated document stays as it is");
    }
}
