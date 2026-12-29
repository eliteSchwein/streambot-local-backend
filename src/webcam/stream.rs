//! The streams of the configured cameras (TS WebcamStreamHelper): the cloud session of each camera, the ffmpeg
//! pipeline (or the blur worker) that publishes it, and the restarts after a failure.
//!
//! Every change goes through `sync_streams`, which brings each camera to the state its settings, the cloud
//! connection and the connected devices allow. A camera that blurs faces or plates never streams without the
//! blur: if it is unavailable the camera does not stream at all.
use super::{blur_root, cameras, control::{Control, CONFIRM_WITHIN}, devices::Device, emit_update, encoders::{Codec, Encoder, Kind}, ffmpeg, find_device, is_blur_installed, local_publish_url, microphones::{self, Microphone}, pipeline, runtime_state, tuning::Told, Camera, Credentials, Runtime};
use crate::{internal::{log, runtime}, macros::js};
use regex::Regex;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::{process::Stdio, sync::{atomic::{AtomicBool, Ordering::SeqCst}, Arc, LazyLock}, time::{Duration, Instant}};
use tokio::{io::{AsyncBufReadExt, AsyncRead, BufReader}, process::Child, sync::{watch, Notify}, task::AbortHandle};

const RESTART_DELAYS: [Duration; 4] = [Duration::from_secs(2), Duration::from_secs(5), Duration::from_secs(10), Duration::from_secs(30)];
/// A pipeline that ran this long resets the restart backoff.
const STABLE_RUN: Duration = Duration::from_secs(60);
/// Failed starts with a cloud output before the camera streams without it.
const CLOUD_FAILURES_BEFORE_LOCAL_ONLY: usize = 2;
const CREDENTIALS_TIMEOUT: Duration = Duration::from_secs(15);
/// ffmpeg prints nothing when everything works: a few seconds without an exit count as streaming.
const STREAMING_AFTER: Duration = Duration::from_secs(3);
const KILL_AFTER: Duration = Duration::from_secs(5);
const MAX_LOGGED_LINES: usize = 30;
/// Harmless messages printed on every start (MJPEG full-range input, Pulse layout guess, OpenCV DNN backend notice)
/// or for a volume change.
static IGNORED_OUTPUT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"deprecated pixel format used|Guessed Channel Layout|setPreferableTarget|^Enter command: |^Command reply for stream ").unwrap());

/// What the blur worker runs on: faces on a Coral (`coral:usb:0`), the GPU, the Rockchip NPU, an AMD NPU
/// (`xdna1`, `xdna2`) or the CPU; plates (onnxruntime) on the GPU, an AMD NPU or the CPU.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Effective { pub face: String, pub plate: &'static str }

impl Default for Effective { fn default() -> Self { Self { face: "cpu".into(), plate: "cpu" } } }

#[derive(Debug, Clone, PartialEq)]
pub enum StreamState { Disabled, WaitingForDevice, Requesting, Starting, Streaming, Error }

impl StreamState {
    pub fn name(&self) -> &'static str {
        match self { Self::Disabled => "disabled", Self::WaitingForDevice => "waiting_for_device", Self::Requesting => "requesting", Self::Starting => "starting", Self::Streaming => "streaming", Self::Error => "error" }
    }
}

/// The running pipeline: how to stop it, and how to change its volumes.
pub struct Running { stop: Arc<Notify>, control: Option<Control> }

/// What the panels show about one camera's stream, and what keeps it going.
pub struct Stream {
    pub state: StreamState,
    pub error: String,
    pub credentials: Option<Credentials>,
    /// Why the cloud output is missing while the local stream runs.
    pub cloud_error: String,
    /// The running pipeline also publishes to the cloud.
    pub cloud_output: bool,
    /// Label of the encoder the running pipeline uses.
    pub encoder: String,
    pub accelerator: Effective,
    /// Live info from the blur worker: detectors in use, fps, detection fps.
    pub worker: Map<String, Value>,
    pub requested: bool,
    pub credentials_timer: Option<AbortHandle>,
    pub pipeline: Option<Running>,
    /// Resolves when the last stopped process exited (it may still hold the camera for a moment).
    pub exited: watch::Receiver<bool>,
    /// Bumped on every start and stop; delayed work checks that it is still current.
    pub generation: u64,
    /// Settings and accelerator the running pipeline was started with.
    pub signature: String,
    pub restart_timer: Option<AbortHandle>,
    pub restart_attempt: usize,
    pub started_at: Option<Instant>,
    /// What ffmpeg said about why it ended, in words for the panel (empty = unknown).
    pub hint: String,
}

impl Default for Stream {
    fn default() -> Self {
        Self {
            state: StreamState::Disabled, error: String::new(), credentials: None, cloud_error: String::new(), cloud_output: false, encoder: String::new(), accelerator: Effective::default(), worker: Map::new(),
            requested: false, credentials_timer: None, pipeline: None, exited: watch::channel(true).1, generation: 0, signature: String::new(), restart_timer: None, restart_attempt: 0, started_at: None, hint: String::new(),
        }
    }
}

/// Work `reconcile` leaves for the caller, because it needs to await or spawn.
#[derive(Debug)]
pub enum Effect {
    Spawn { id: String, generation: u64, camera: Box<Camera>, microphones: Vec<Microphone>, accelerator: Effective, previous_exit: watch::Receiver<bool> },
    CredentialsTimer(String),
}

fn set_state(stream: &mut Stream, state: StreamState, error: &str) {
    if stream.state == state && stream.error == error { return; }
    stream.state = state;
    stream.error = error.to_owned();
}

fn clear_credentials(stream: &mut Stream, id: &str, notify_cloud: bool, cloud_open: bool, send: &mut dyn FnMut(Value) -> bool) {
    if let Some(timer) = stream.credentials_timer.take() { timer.abort(); }
    if notify_cloud && (stream.credentials.is_some() || stream.requested) && cloud_open { send(json!({"type": "webcam_stream_stop", "camera_id": id})); }
    stream.credentials = None;
    stream.requested = false;
}

fn request_credentials(stream: &mut Stream, camera: &Camera, send: &mut dyn FnMut(Value) -> bool, effects: &mut Vec<Effect>) {
    if stream.requested { return; }
    if !send(json!({"type": "webcam_stream_start", "camera_id": camera.id, "name": camera.name})) { return; }
    stream.requested = true;
    if stream.pipeline.is_none() { set_state(stream, StreamState::Requesting, ""); }
    effects.push(Effect::CredentialsTimer(camera.id.clone()));
}

/// Asks the pipeline to stop: SIGTERM to its process group, SIGKILL after five seconds.
pub fn stop_pipeline(stream: &mut Stream, id: &str, reason: &str) {
    stream.generation += 1;
    if let Some(timer) = stream.restart_timer.take() { timer.abort(); }
    stream.signature.clear();
    stream.encoder.clear();
    stream.worker.clear();
    if let Some(running) = stream.pipeline.take() {
        running.stop.notify_one();
        log::regular(&format!("webcam stream {id} stopped ({reason})"));
    }
}

fn signature(camera: &Camera, microphones: &[&Microphone], accelerator: &Effective, credentials: Option<&Credentials>) -> String {
    let mut relevant = json!(camera);
    if let Some(map) = relevant.as_object_mut() {
        map.remove("name");
        // Only the connected ones, and without their volume: that changes while the pipeline runs.
        map.insert("microphones".into(), microphones.iter().map(|microphone| json!([microphone.id, microphone.source, microphone.noise_reduction])).collect());
    }
    // New or lost cloud credentials restart the pipeline with or without the cloud output.
    json!({"camera": relevant, "accelerator": accelerator, "cloud": credentials.map_or("", |credentials| credentials.publish_url.as_str())}).to_string()
}

fn start_pipeline(stream: &mut Stream, camera: &Camera, microphones: &[&Microphone], accelerator: &Effective, effects: &mut Vec<Effect>) {
    stop_pipeline(stream, &camera.id, "restart");
    stream.generation += 1;
    stream.signature = signature(camera, microphones, accelerator, stream.credentials.as_ref());
    set_state(stream, StreamState::Starting, "");
    // V4L2 devices can only be opened once: the spawn waits until the previous process released the camera.
    effects.push(Effect::Spawn { id: camera.id.clone(), generation: stream.generation, camera: Box::new(camera.clone()), microphones: microphones.iter().map(|microphone| (*microphone).clone()).collect(), accelerator: accelerator.clone(), previous_exit: stream.exited.clone() });
}

/// TS `syncStreams` without the side effects that await: every camera goes to the state its settings, the cloud
/// connection and the devices allow.
pub fn reconcile(state: &mut Runtime, cameras: &[Camera], blur_installed: bool, send: &mut dyn FnMut(Value) -> bool) -> Vec<Effect> {
    let mut effects = Vec::new();
    let accelerators = super::assign_accelerators(cameras, &state.accelerators);
    let cloud_open = state.cloud_open;
    let encoders_probed = state.encoders_probed;

    let removed: Vec<String> = state.streams.keys().filter(|id| !cameras.iter().any(|camera| &camera.id == *id)).cloned().collect();
    for id in removed {
        if let Some(mut stream) = state.streams.remove(&id) {
            stop_pipeline(&mut stream, &id, "camera removed");
            clear_credentials(&mut stream, &id, true, cloud_open, send);
        }
    }

    for camera in cameras {
        let devices: &[Device] = &state.devices;
        let present = find_device(devices, &camera.device).is_some();
        let stream = state.streams.entry(camera.id.clone()).or_default();
        let accelerator = accelerators.get(&camera.id).cloned().unwrap_or_default();

        if !camera.enabled {
            stop_pipeline(stream, &camera.id, "disabled");
            clear_credentials(stream, &camera.id, true, cloud_open, send);
            set_state(stream, StreamState::Disabled, "");
            continue;
        }
        if !present {
            // Unplugged: end the cloud session so the viewer link goes offline.
            stop_pipeline(stream, &camera.id, "camera disconnected");
            clear_credentials(stream, &camera.id, true, cloud_open, send);
            set_state(stream, StreamState::WaitingForDevice, "");
            continue;
        }
        if camera.blur() && !blur_installed {
            // Fail closed: never stream unblurred, and do not keep a cloud session open that looks live.
            stop_pipeline(stream, &camera.id, "privacy blur not installed");
            clear_credentials(stream, &camera.id, true, cloud_open, send);
            set_state(stream, StreamState::Error, "privacy blur is enabled but not installed");
            continue;
        }
        if !cloud_open {
            // The cloud invalidates publish credentials on disconnect; the local stream keeps running (restarted without the cloud output).
            clear_credentials(stream, &camera.id, false, cloud_open, send);
        } else if stream.credentials.is_none() && stream.cloud_error.is_empty() {
            request_credentials(stream, camera, send, &mut effects);
            // Wait for the answer so the camera is not restarted right after starting; a running local stream keeps going meanwhile.
            if stream.requested { continue; }
        }

        // The encoders are probed in the background after startup; the cameras start when they are known.
        if !encoders_probed {
            if stream.pipeline.is_none() { set_state(stream, StreamState::Starting, ""); }
            continue;
        }
        let microphones = microphones::connected(camera, &state.microphones, &state.audio_sources);
        let wanted = signature(camera, &microphones, &accelerator, stream.credentials.as_ref());
        if stream.pipeline.is_some() && stream.signature != wanted {
            stream.restart_attempt = 0;
            start_pipeline(stream, camera, &microphones, &accelerator, &mut effects);
        } else if stream.pipeline.is_none() && stream.restart_timer.is_none() && stream.state != StreamState::Error {
            start_pipeline(stream, camera, &microphones, &accelerator, &mut effects);
        }
    }
    effects
}

// --- running the effects ---------------------------------------------------------------------------------------------

static SYNC_RUNNING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static SYNC_PENDING: AtomicBool = AtomicBool::new(false);

/// Brings every camera to the state it should be in, then tells the panels. Called after every change; changes
/// that arrive meanwhile cause one more run.
pub fn sync_streams() { runtime::spawn(sync_now()); }

pub(crate) async fn sync_now() {
    let Ok(_running) = SYNC_RUNNING.try_lock() else { SYNC_PENDING.store(true, SeqCst); return };
    loop {
        SYNC_PENDING.store(false, SeqCst);
        microphones::reload().await;
        let cameras = cameras().await;
        let effects = { let mut state = runtime_state(); reconcile(&mut state, &cameras, is_blur_installed(), &mut |message| crate::cloud::send_raw(message)) };
        apply(effects);
        emit_update();
        if !SYNC_PENDING.load(SeqCst) { return; }
    }
}

fn apply(effects: Vec<Effect>) {
    for effect in effects {
        match effect {
            Effect::CredentialsTimer(id) => {
                let timer_id = id.clone();
                let task = runtime::spawn(async move {
                    tokio::time::sleep(CREDENTIALS_TIMEOUT).await;
                    credentials_timeout(&timer_id);
                });
                if let Some(stream) = runtime_state().streams.get_mut(&id) && let Some(previous) = stream.credentials_timer.replace(task.abort_handle()) { previous.abort(); }
            }
            Effect::Spawn { id, generation, camera, microphones, accelerator, mut previous_exit } => {
                runtime::spawn(async move {
                    let _ = previous_exit.wait_for(|exited| *exited).await;
                    spawn_pipeline(&id, generation, &camera, &microphones, &accelerator);
                });
            }
        }
    }
}

/// Tells the running pipelines the volumes and filter values that changed. A pipeline that does not take them restarts with the right
/// ones, so that a muted microphone never stays audible.
pub(crate) fn apply_volumes() {
    let mut failed = false;
    let mut state = runtime_state();
    let Runtime { streams, microphones, .. } = &mut *state;
    for (id, stream) in streams.iter_mut() {
        let Some(control) = stream.pipeline.as_mut().and_then(|running| running.control.as_mut()) else { continue };
        match control.update(microphones) {
            Ok(false) => {}
            Ok(true) => { runtime::spawn(check_volumes(id.clone(), stream.generation)); }
            Err(error) => { log::warn(&format!("webcam {id}: sound not changed, restarting the stream: {error}")); stream.signature.clear(); failed = true; }
        }
    }
    drop(state);
    if failed { sync_streams(); }
}

async fn check_volumes(id: String, generation: u64) {
    tokio::time::sleep(CONFIRM_WITHIN).await;
    {
        let mut state = runtime_state();
        let Some(stream) = state.streams.get_mut(&id).filter(|stream| stream.generation == generation) else { return };
        if !stream.pipeline.as_ref().and_then(|running| running.control.as_ref()).is_some_and(Control::is_ignored) { return; }
        log::warn(&format!("webcam {id}: ffmpeg did not change the sound, restarting the stream"));
        stream.signature.clear();
    }
    sync_streams();
}

fn credentials_timeout(id: &str) {
    {
        let mut state = runtime_state();
        let Some(stream) = state.streams.get_mut(id) else { return };
        stream.credentials_timer = None;
        if stream.credentials.is_some() || !stream.requested { return; }
        stream.requested = false;
        // Not requested again until the cloud reconnects; streams locally meanwhile.
        stream.cloud_error = "the cloud did not answer the stream request (cloud backend too old?)".into();
        log::warn(&format!("webcam {id}: {}, streaming locally only", stream.cloud_error));
    }
    sync_streams();
}

/// Cloud websocket opened or closed (called by the cloud client).
pub fn handle_cloud_state(open: bool) {
    {
        let mut state = runtime_state();
        state.cloud_open = open;
        // A new cloud session gets a new chance to publish.
        for stream in state.streams.values_mut() { stream.cloud_error.clear(); }
    }
    sync_streams();
}

/// `webcam_stream_credentials` from the cloud.
pub fn handle_cloud_message(message: &Value) {
    let id = message.get("camera_id").map(js::to_string).unwrap_or_default();
    {
        let mut state = runtime_state();
        let Some(stream) = state.streams.get_mut(&id) else { return };
        if let Some(timer) = stream.credentials_timer.take() { timer.abort(); }
        let text = |key: &str| message.get(key).filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default();
        let publish_url = text("publish_url");
        if !publish_url.starts_with("srt://") {
            stream.requested = false;
            stream.cloud_error = "invalid stream credentials from the cloud".into();
            log::warn(&format!("webcam {id}: {}, streaming locally only", stream.cloud_error));
        } else {
            stream.credentials = Some(Credentials { publish_url, viewer_url: text("viewer_url"), rtsp_url: text("rtsp_url"), publish_rtsp_url: text("publish_rtsp_url") });
            stream.requested = false;
            stream.cloud_error.clear();
            stream.restart_attempt = 0;
            // A fresh session: retry even after an earlier error.
            stream.state = StreamState::Starting;
        }
    }
    sync_streams();
}

// --- starting a pipeline -----------------------------------------------------------------------------------------------

fn pick_encoder(encoders: &[Encoder], setting: &str, codec: Codec) -> Option<Encoder> {
    let for_codec: Vec<&Encoder> = encoders.iter().filter(|encoder| encoder.codec == codec).collect();
    if setting != "auto" {
        if let Some(found) = for_codec.iter().find(|encoder| Some(encoder.kind) == Kind::parse(setting)) { return Some((*found).clone()); }
        log::notice(&format!("webcam encoder {setting} cannot encode {}, using automatic selection", codec.name()));
    }
    for_codec.first().map(|encoder| (*encoder).clone())
}

fn spawn_child(pipeline: PipelineCommand) -> std::io::Result<Child> {
    let mut command = tokio::process::Command::new(&pipeline.program);
    // Keep the worker and any ffmpeg children in the same process group.
    command.args(pipeline.args).envs(pipeline.env).stdin(Stdio::null())
        .stdout(Stdio::null()).stderr(Stdio::piped()).kill_on_drop(true).process_group(0);
    command.spawn()
}

struct PipelineCommand {
    program: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
}

/// A program for the pipeline: the blur worker (config file with the publish password, owner only) or one ffmpeg.
fn command_for(camera: &Camera, options: &pipeline::Options, accelerator: &Effective, capture_fps: u64, encoder: &Encoder) -> Result<PipelineCommand, String> {
    let mut env: Vec<(String, String)> = encoder.env.iter().map(|(key, value)| (key.clone(), value.clone())).collect();
    if !camera.blur() {
        let mut command = pipeline::build_direct_command(options)?;
        let program = command.remove(0);
        return Ok(PipelineCommand { program, args: command, env });
    }
    let commands = pipeline::build_blur_commands(options)?;
    let run_dir = blur_root().join("run");
    create_private_dir(&run_dir).map_err(|error| error.to_string())?;
    let config_path = run_dir.join(format!("worker-{}.json", camera.id));
    let config = json!({
        "width": camera.width, "height": camera.height, "fps": capture_fps,
        "faces": camera.blur_faces || camera.show_detections, "plates": camera.blur_plates || camera.show_detections,
        "show_detections": camera.show_detections, "blur_faces": camera.blur_faces, "blur_plates": camera.blur_plates,
        "face_accelerator": accelerator.face, "plate_accelerator": accelerator.plate,
        "models_dir": blur_root().join("models"), "capture_args": commands.capture, "encode_args": commands.encode,
    });
    write_private_file(&config_path, config.to_string().as_bytes()).map_err(|error| error.to_string())?;
    let root = blur_root();
    let xdna = accelerator.face.starts_with("xdna") || accelerator.plate.starts_with("xdna");
    let library = super::blur::library_search_path(&root, xdna).map_err(|error| error.to_string())?;
    if xdna { env.push(("XLNX_ONNX_EP_REPORT_FILE".into(), super::blur::XDNA_REPORT_FILE.into())); }
    if xdna && std::env::var_os("XILINX_XRT").is_none() && let Some(prefix) = super::blur::xrt_prefix() {
        env.push(("XILINX_XRT".into(), prefix.into()));
    }
    env.push(("LD_LIBRARY_PATH".into(), library.to_string_lossy().into_owned()));
    Ok(PipelineCommand {
        program: std::env::current_exe().map_err(|error| error.to_string())?.to_string_lossy().into_owned(),
        args: vec!["--webcam-blur-worker".into(), config_path.to_string_lossy().into_owned()],
        env,
    })
}

fn create_private_dir(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(path)
}

/// Holds the publish password: owner only, from the first byte on.
fn write_private_file(path: &std::path::Path, content: &[u8]) -> std::io::Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    file.write_all(content)
}

/// The FIFO for the volumes, in the private folder of the worker configs. The volumes are the current ones: they can
/// have changed since the start was planned.
fn create_control(id: &str, generation: u64, microphones: &[Microphone], current: &[Microphone]) -> Result<Option<Control>, String> {
    if microphones.is_empty() { return Ok(None); }
    let folder = blur_root().join("run");
    // One that was removed in between starts silent.
    let now: Vec<Microphone> = microphones.iter().map(|microphone| current.iter().find(|other| other.id == microphone.id).map_or_else(|| Microphone { muted: true, ..microphone.clone() },
        |other| Microphone { source: microphone.source.clone(), noise_reduction: microphone.noise_reduction, ..other.clone() })).collect();
    create_private_dir(&folder).and_then(|()| Control::create(folder.join(format!("volume-{id}-{generation}")), Told::new(&now))).map(Some).map_err(|error| format!("no volume control: {error}"))
}

fn spawn_pipeline(id: &str, generation: u64, camera: &Camera, microphones: &[Microphone], accelerator: &Effective) {
    let mut state = runtime_state();
    let Runtime { streams, devices, encoders, microphones: current, .. } = &mut *state;
    let Some(stream) = streams.get_mut(id).filter(|stream| stream.generation == generation) else { return };

    let Some(device) = find_device(devices, &camera.device).cloned() else { set_state(stream, StreamState::WaitingForDevice, ""); drop(state); emit_update(); return };
    let codec = Codec::parse(&camera.codec).unwrap_or(Codec::H264);
    let Some(encoder) = pick_encoder(encoders, &camera.encoder, codec) else {
        let label = match codec { Codec::H264 => "H.264", Codec::H265 => "H.265", Codec::Av1 => "AV1" };
        set_state(stream, StreamState::Error, &if codec == Codec::Av1 { "no AV1 hardware encoder available".to_owned() } else { format!("ffmpeg has no working {label} encoder") });
        drop(state);
        emit_update();
        return;
    };
    // A cloud output that keeps failing (or was refused) is left out: the camera works without the cloud.
    let credentials = stream.credentials.clone().filter(|_| stream.cloud_error.is_empty());
    // AV1 is published over RTSP, which older cloud backends do not offer.
    let cloud_url = credentials.as_ref().map(|credentials| if encoder.codec == Codec::Av1 { credentials.publish_rtsp_url.clone() } else { credentials.publish_url.clone() }).unwrap_or_default();
    if credentials.is_some() && cloud_url.is_empty() { stream.cloud_error = "the cloud backend does not support AV1 publishing yet (update it)".into(); }
    let blur = camera.blur();
    if blur && !is_blur_installed() {
        // Fail closed (also checked in `reconcile` before the cloud request).
        set_state(stream, StreamState::Error, "privacy blur is enabled but not installed");
        drop(state);
        emit_update();
        return;
    }

    let positive = |value: i64| u64::try_from(value).unwrap_or(0);
    let local_url = local_publish_url(&camera.id);
    let capture = pipeline::choose_capture(&device, positive(camera.width), positive(camera.height), positive(camera.fps));
    // Without its microphones a camera would stream silently and nobody would know why.
    let started = create_control(id, generation, microphones, current).and_then(|control| {
        let options = pipeline::Options {
            ffmpeg: ffmpeg(),
            // The stable udev link, so a renumbered /dev/videoN still works.
            camera_input: pipeline::build_camera_input(&camera.device, capture.input_format, &capture.size, capture.fps),
            width: positive(camera.width), height: positive(camera.height), fps: capture.fps, bitrate_kbps: positive(camera.bitrate_kbps),
            microphones: microphones.iter().zip(control.iter().flat_map(Control::chains)).map(|(microphone, chain)| pipeline::AudioInput { source: microphone.source.clone(), chain }).collect(),
            control: control.as_ref().map(|control| control.path().to_owned()), encoder: encoder.clone(),
            publish_url: credentials.as_ref().map(|credentials| credentials.publish_url.clone()).unwrap_or_default(),
            publish_rtsp_url: credentials.as_ref().map(|credentials| credentials.publish_rtsp_url.clone()).unwrap_or_default(),
            local_rtsp_url: local_url.clone(),
        };
        let command = command_for(camera, &options, accelerator, capture.fps, &encoder)?;
        if cfg!(test) { return Err(format!("{} is disabled in tests", command.program)); }
        Ok((spawn_child(command).map_err(|error| error.to_string())?, control))
    });
    let (mut child, control) = match started {
        Ok(started) => started,
        Err(error) => {
            log::warn(&format!("webcam {} pipeline failed to start: {error}", camera.name));
            schedule_restart(stream, id, "stream stopped (code none)");
            drop(state);
            emit_update();
            return;
        }
    };

    let (stop, (exit_sender, exit_receiver)) = (Arc::new(Notify::new()), watch::channel(false));
    let pid = child.id();
    stream.pipeline = Some(Running { stop: stop.clone(), control });
    stream.exited = exit_receiver;
    stream.started_at = Some(Instant::now());
    stream.encoder = encoder.label.clone();
    stream.cloud_output = !cloud_url.is_empty();
    stream.accelerator = accelerator.clone();
    stream.worker.clear();
    stream.hint.clear();
    log::notice(&format!("webcam {}: {} {}@{} -> {}x{}, {}{}{} -> {}", camera.name, device.name, capture.size, capture.fps, camera.width, camera.height, encoder.label,
        if blur { format!(", privacy blur (faces: {}, plates: {})", accelerator.face, accelerator.plate) } else { String::new() },
        if microphones.is_empty() { String::new() } else { format!(", {}", microphones.iter().map(|microphone| microphone.name.as_str()).collect::<Vec<_>>().join(" + ")) },
        [cloud_url.as_str(), local_url.as_str()].iter().filter(|url| !url.is_empty()).map(|url| pipeline::redact_url(url)).collect::<Vec<_>>().join(" + ")));
    if let Some(stderr) = child.stderr.take() { runtime::spawn(read_output(id.to_owned(), generation, camera.name.clone(), stderr)); }
    runtime::spawn(supervise(id.to_owned(), generation, child, pid, stop, exit_sender, !blur));
    drop(state);
    emit_update();
}

/// The text of a signal for the status line.
fn signal_name(signal: i32) -> String {
    match signal { 1 => "SIGHUP".into(), 2 => "SIGINT".into(), 6 => "SIGABRT".into(), 9 => "SIGKILL".into(), 11 => "SIGSEGV".into(), 13 => "SIGPIPE".into(), 15 => "SIGTERM".into(), other => format!("signal {other}") }
}

/// Sends a signal to a pipeline's process group; the group dies together.
fn signal_group(pid: Option<u32>, signal: &str) {
    let Some(pid) = pid else { return };
    let _ = std::process::Command::new("kill").args([&format!("-{signal}"), "--", &format!("-{pid}")]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
}

/// Whether a process of the group still runs. Finished ones do not count: they hold no camera, but stay in the process
/// table until PID 1 reaps them, which it never does in a container without an init.
fn group_is_running(group: i32) -> bool {
    // SAFETY: signal 0 only checks whether the group exists.
    if unsafe { libc::kill(-group, 0) } != 0 { return false; }
    // Without /proc the answer of the kernel has to do.
    let Ok(processes) = std::fs::read_dir("/proc") else { return true };
    processes.flatten().filter(|entry| entry.file_name().as_encoded_bytes()[0].is_ascii_digit()).any(|entry| {
        let stat = std::fs::read_to_string(entry.path().join("stat")).unwrap_or_default();
        // `pid (name) state ppid pgrp ...`; the name can contain spaces and brackets.
        let mut fields = stat.rsplit_once(')').map_or("", |(_, rest)| rest).split_whitespace();
        let state = fields.next();
        fields.nth(1).and_then(|field| field.parse().ok()) == Some(group) && !matches!(state, Some("Z" | "X"))
    })
}

/// Waits until no process of the group is left: the ffmpeg that holds the camera can outlive the blur worker.
/// Stragglers are killed after `patience`.
async fn group_gone(pid: Option<u32>, patience: Duration) {
    let Some(group) = pid.and_then(|pid| i32::try_from(pid).ok()) else { return };
    let alive = || group_is_running(group);
    let wait = async { while alive() { tokio::time::sleep(Duration::from_millis(20)).await; } };
    if tokio::time::timeout(patience, wait).await.is_ok() { return; }
    signal_group(pid, "KILL");
    let _ = tokio::time::timeout(Duration::from_secs(1), async { while alive() { tokio::time::sleep(Duration::from_millis(20)).await; } }).await;
}

/// Owns the process: waits for it, stops it on request (SIGTERM, SIGKILL after five seconds), and handles its end.
async fn supervise(id: String, generation: u64, mut child: Child, pid: Option<u32>, stop: Arc<Notify>, exited: watch::Sender<bool>, announce_streaming: bool) {
    use std::os::unix::process::ExitStatusExt;
    let streaming = tokio::time::sleep(STREAMING_AFTER);
    tokio::pin!(streaming);
    let mut armed = announce_streaming;
    let status = loop {
        tokio::select! {
            status = child.wait() => break status,
            _ = stop.notified() => {
                signal_group(pid, "TERM");
                match tokio::time::timeout(KILL_AFTER, child.wait()).await {
                    Ok(status) => break status,
                    Err(_) => { signal_group(pid, "KILL"); break child.wait().await; }
                }
            }
            _ = &mut streaming, if armed => {
                armed = false;
                let mut state = runtime_state();
                if let Some(stream) = state.streams.get_mut(&id).filter(|stream| stream.generation == generation && stream.pipeline.is_some()) { set_state(stream, StreamState::Streaming, ""); drop(state); emit_update(); }
            }
        }
    };
    group_gone(pid, KILL_AFTER).await;
    let _ = exited.send(true);
    let description = match status {
        Ok(status) => format!("stream stopped (code {}{})", status.code().map_or("none".to_owned(), |code| code.to_string()), status.signal().map_or(String::new(), |signal| format!(", {}", signal_name(signal)))),
        Err(error) => format!("stream stopped ({error})"),
    };
    {
        let mut state = runtime_state();
        // Stopped or replaced on purpose: nothing to restart.
        let Some(stream) = state.streams.get_mut(&id).filter(|stream| stream.generation == generation) else { return };
        stream.pipeline = None;
        schedule_restart(stream, &id, &description);
    }
    emit_update();
}

/// The pipeline ended without being stopped: the state says so and a restart follows, with a growing delay.
fn schedule_restart(stream: &mut Stream, id: &str, description: &str) {
    if stream.started_at.is_some_and(|started| started.elapsed() >= STABLE_RUN) { stream.restart_attempt = 0; }
    let delay = RESTART_DELAYS[stream.restart_attempt.min(RESTART_DELAYS.len() - 1)];
    stream.restart_attempt += 1;
    // The camera must work without the cloud: when the cloud relay cannot be reached the stream goes on locally,
    // until the cloud reconnects or sends new credentials.
    if stream.cloud_output && stream.restart_attempt >= CLOUD_FAILURES_BEFORE_LOCAL_ONLY && stream.cloud_error.is_empty() {
        // Only AV1 goes over RTSP, so its port can be closed while the other codecs work.
        let hint = if stream.encoder.starts_with(Codec::Av1.label()) { " (AV1 needs the RTSP port of the cloud server, H.264 and H.265 do not)" } else { "" };
        stream.cloud_error = format!("the cloud stream could not be published, streaming locally only{hint}");
        log::warn(&format!("webcam {id}: {}", stream.cloud_error));
    }
    let reason = if stream.hint.is_empty() { description.to_owned() } else { std::mem::take(&mut stream.hint) };
    set_state(stream, StreamState::Error, &format!("{reason}, restarting in {}s", delay.as_secs()));
    let (id, generation) = (id.to_owned(), stream.generation);
    let timer = runtime::spawn(async move {
        tokio::time::sleep(delay).await;
        {
            let mut state = runtime_state();
            let Some(stream) = state.streams.get_mut(&id).filter(|stream| stream.generation == generation) else { return };
            stream.restart_timer = None;
            // A transient error state must not block the retry.
            stream.state = StreamState::Starting;
        }
        sync_streams();
    });
    if let Some(previous) = stream.restart_timer.replace(timer.abort_handle()) { previous.abort(); }
}

/// stderr of the pipeline: ffmpeg warnings and the `STATUS {...}` lines of the blur worker.
async fn read_output(id: String, generation: u64, name: String, stream: impl AsyncRead + Unpin) {
    let mut lines = BufReader::new(stream).lines();
    let mut logged = 0;
    while let Ok(Some(raw)) = lines.next_line().await {
        let line = raw.trim();
        if line.is_empty() { continue; }
        // A stopped pipeline exits with broken pipes and the like; not worth logging.
        if !runtime_state().streams.get(&id).is_some_and(|stream| stream.generation == generation) { continue; }
        if let Some(status) = line.strip_prefix("STATUS ") {
            let Ok(Value::Object(status)) = serde_json::from_str::<Value>(status) else { continue };
            let error = (status.get("state") == Some(&json!("error"))).then(|| js::to_string(&status["error"]));
            let became_streaming = status.get("state") == Some(&json!("streaming"));
            {
                let mut state = runtime_state();
                let Some(stream) = state.streams.get_mut(&id).filter(|stream| stream.generation == generation) else { continue };
                stream.worker.extend(status);
                if became_streaming && stream.state != StreamState::Streaming { set_state(stream, StreamState::Streaming, ""); }
            }
            if let Some(error) = error { log::warn(&format!("webcam {name} blur: {error}")); }
            emit_update();
            continue;
        }
        if line.contains("Device or resource busy")
            && let Some(stream) = runtime_state().streams.get_mut(&id).filter(|stream| stream.generation == generation) { stream.hint = "the camera is in use by another program (OBS?)".into(); }
        if let Some(control) = runtime_state().streams.get_mut(&id).filter(|stream| stream.generation == generation).and_then(|stream| stream.pipeline.as_mut()).and_then(|running| running.control.as_mut()) { control.read(line); }
        if IGNORED_OUTPUT.is_match(line) { continue; }
        // ffmpeg can repeat warnings every frame; keep the log readable.
        if logged < MAX_LOGGED_LINES { logged += 1; log::warn(&format!("webcam {name}: {}", pipeline::redact_line(line))); }
    }
}

/// Stops every pipeline and waits (shortly) until they released the cameras.
pub async fn shutdown_streams() {
    let waiting: Vec<watch::Receiver<bool>> = {
        let mut state = runtime_state();
        state.streams.iter_mut().map(|(id, stream)| { stop_pipeline(stream, id, "shutdown"); stream.exited.clone() }).collect()
    };
    let _ = tokio::time::timeout(KILL_AFTER + Duration::from_secs(1), async { for mut exited in waiting { let _ = exited.wait_for(|done| *done).await; } }).await;
}

/// Removes a camera's stream (its pipeline, its cloud session stays untouched here).
pub fn drop_stream(id: &str) {
    let mut state = runtime_state();
    if let Some(mut stream) = state.streams.remove(id) {
        stop_pipeline(&mut stream, id, "camera removed");
        if let Some(timer) = stream.credentials_timer.take() { timer.abort(); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::webcam::devices::Device;

    fn device(path: &str) -> Device { Device { path: path.into(), node: "/dev/video0".into(), stable: "by-id", name: "Cam".into(), formats: Vec::new() } }
    fn camera(id: &str, enabled: bool) -> Camera { Camera { enabled, ..Camera::defaults(id.into(), id.into(), "/dev/v4l/by-id/cam".into()) } }
    fn runtime_with(devices: &[&str], cloud_open: bool) -> Runtime { Runtime { encoders_probed: true, devices: devices.iter().map(|path| device(path)).collect(), cloud_open, ..Runtime::default() } }
    fn credentials() -> Credentials { Credentials { publish_url: "srt://cloud?streamid=publish:secret".into(), viewer_url: "https://view".into(), rtsp_url: String::new(), publish_rtsp_url: String::new() } }

    #[tokio::test]
    async fn the_camera_is_free_only_when_the_whole_group_is_gone() {
        let spawn = |script: &str| tokio::process::Command::new("sh").args(["-c", script]).process_group(0).stdout(Stdio::null()).spawn().unwrap();
        // The leader exits at once, its child goes on for a moment.
        let mut leader = spawn("sleep 0.4 & exit 0");
        let pid = leader.id();
        leader.wait().await.unwrap();
        let started = Instant::now();
        group_gone(pid, Duration::from_secs(5)).await;
        assert!((Duration::from_millis(200)..Duration::from_secs(3)).contains(&started.elapsed()), "{:?}", started.elapsed());

        let mut leader = spawn("sleep 30 & exit 0");
        let pid = leader.id();
        leader.wait().await.unwrap();
        let started = Instant::now();
        group_gone(pid, Duration::from_millis(100)).await;
        assert!(started.elapsed() < Duration::from_secs(3), "stragglers are killed");
    }

    #[test]
    fn cameras_follow_enabled_device_and_blur_availability() {
        let mut sent = Vec::new();
        let mut send = |message: Value| { sent.push(message); true };
        let mut state = runtime_with(&["/dev/v4l/by-id/cam"], false);
        let mut off = camera("off", false);
        off.device = "/dev/v4l/by-id/cam".into();
        let mut gone = camera("gone", true);
        gone.device = "/dev/missing".into();
        let mut blurred = camera("blurred", true);
        blurred.blur_faces = true;
        let plain = camera("plain", true);
        let effects = reconcile(&mut state, &[off, gone, blurred, plain], false, &mut send);
        let states: Vec<(&str, &str, &str)> = ["off", "gone", "blurred", "plain"].iter().map(|id| (*id, state.streams[*id].state.name(), state.streams[*id].error.as_str())).collect();
        assert_eq!(states, [("off", "disabled", ""), ("gone", "waiting_for_device", ""), ("blurred", "error", "privacy blur is enabled but not installed"), ("plain", "starting", "")]);
        // Only the plain camera starts; the blurred one fails closed.
        assert_eq!(effects.len(), 1);
        assert!(matches!(&effects[0], Effect::Spawn { id, .. } if id == "plain"));
        assert!(sent.is_empty(), "no cloud session while the cloud is closed");
    }

    #[test]
    fn an_open_cloud_is_asked_for_credentials_once_and_the_pipeline_waits_for_them() {
        let mut sent = Vec::new();
        let mut state = runtime_with(&["/dev/v4l/by-id/cam"], true);
        let cameras = [camera("a", true)];
        let first = reconcile(&mut state, &cameras, true, &mut |message| { sent.push(message); true });
        assert_eq!(sent, [json!({"type": "webcam_stream_start", "camera_id": "a", "name": "a"})]);
        assert!(matches!(first.as_slice(), [Effect::CredentialsTimer(id)] if id == "a"));
        assert_eq!(state.streams["a"].state, StreamState::Requesting);
        let second = reconcile(&mut state, &cameras, true, &mut |message| { sent.push(message); true });
        assert!(second.is_empty() && sent.len() == 1, "the request is not repeated while it is pending");

        // The answer arrives: the pipeline starts with the cloud output.
        let stream = state.streams.get_mut("a").unwrap();
        stream.requested = false;
        stream.credentials = Some(credentials());
        let third = reconcile(&mut state, &cameras, true, &mut |message| { sent.push(message); true });
        assert!(matches!(third.as_slice(), [Effect::Spawn { id, .. }] if id == "a"), "{third:?}");

        // The cloud goes away: the credentials are void and the pipeline restarts without the cloud output.
        state.cloud_open = false;
        let stream = state.streams.get_mut("a").unwrap();
        stream.pipeline = Some(Running { stop: Arc::new(Notify::new()), control: None });
        let signature_before = stream.signature.clone();
        let fourth = reconcile(&mut state, &cameras, true, &mut |message| { sent.push(message); true });
        assert_ne!(state.streams["a"].signature, signature_before);
        assert!(matches!(fourth.as_slice(), [Effect::Spawn { .. }]));
        assert!(state.streams["a"].credentials.is_none());
    }

    #[test]
    fn a_missing_microphone_restarts_the_stream_without_it_and_a_volume_does_not() {
        let mut state = runtime_with(&["/dev/v4l/by-id/cam"], false);
        let source = |name: &str| crate::webcam::devices::AudioSource { name: name.into(), description: name.into() };
        state.microphones = vec![Microphone::new("m".into(), "Desk".into(), "usb".into())];
        state.audio_sources = vec![source("usb")];
        let cameras = [Camera { microphones: vec!["m".into()], ..camera("a", true) }];
        let started = |state: &mut Runtime| -> Option<usize> {
            let effects = reconcile(state, &cameras, true, &mut |_| true);
            state.streams.get_mut("a").unwrap().pipeline = Some(Running { stop: Arc::new(Notify::new()), control: None });
            match effects.as_slice() { [Effect::Spawn { microphones, .. }] => Some(microphones.len()), _ => None }
        };
        assert_eq!(started(&mut state), Some(1));
        (state.microphones[0].volume, state.microphones[0].muted, state.microphones[0].name) = (20, true, "Table".into());
        (state.microphones[0].gate, state.microphones[0].delay) = (-40, 200);
        assert_eq!(started(&mut state), None, "volume, mute, tuning and name keep the stream running");
        state.audio_sources.clear();
        assert_eq!(started(&mut state), Some(0), "the camera goes on without it");
        state.audio_sources = vec![source("other"), source("usb")];
        assert_eq!(started(&mut state), Some(1), "and takes it back");
        state.microphones[0].noise_reduction = true;
        assert_eq!(started(&mut state), Some(1));
        state.streams.get_mut("a").unwrap().signature.clear();
        assert_eq!(started(&mut state), Some(1), "a pipeline that ignored a volume restarts");
    }

    #[test]
    fn nothing_starts_before_the_encoder_probe_is_done() {
        let mut state = runtime_with(&["/dev/v4l/by-id/cam"], false);
        state.encoders_probed = false;
        let effects = reconcile(&mut state, &[camera("a", true)], true, &mut |_| true);
        assert!(effects.is_empty() && state.streams["a"].state == StreamState::Starting);
        state.encoders_probed = true;
        assert!(matches!(reconcile(&mut state, &[camera("a", true)], true, &mut |_| true).as_slice(), [Effect::Spawn { .. }]));
    }

    #[test]
    fn a_cloud_that_does_not_answer_means_a_local_only_stream() {
        let mut state = runtime_with(&["/dev/v4l/by-id/cam"], true);
        state.streams.entry("a".into()).or_default().cloud_error = "the cloud did not answer the stream request (cloud backend too old?)".into();
        let mut sent = Vec::new();
        let effects = reconcile(&mut state, &[camera("a", true)], true, &mut |message| { sent.push(message); true });
        assert!(sent.is_empty());
        assert!(matches!(effects.as_slice(), [Effect::Spawn { .. }]));
    }

    #[test]
    fn disabling_or_removing_a_camera_ends_its_cloud_session() {
        let mut state = runtime_with(&["/dev/v4l/by-id/cam"], true);
        let stream = state.streams.entry("a".into()).or_default();
        stream.credentials = Some(credentials());
        let gone = Stream { requested: true, ..Default::default() };
        state.streams.insert("removed".into(), gone);
        let mut sent = Vec::new();
        reconcile(&mut state, &[camera("a", false)], true, &mut |message| { sent.push(message); true });
        sent.sort_by_key(|message| message["camera_id"].to_string());
        assert_eq!(sent, [json!({"type": "webcam_stream_stop", "camera_id": "a"}), json!({"type": "webcam_stream_stop", "camera_id": "removed"})]);
        assert!(!state.streams.contains_key("removed") && state.streams["a"].credentials.is_none());
    }

    #[test]
    fn the_restart_delay_grows_and_a_stable_run_resets_it() {
        let mut stream = Stream::default();
        let delays = |stream: &mut Stream| { let before = stream.restart_attempt; if let Some(timer) = stream.restart_timer.take() { timer.abort(); } before };
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let _guard = runtime.enter();
        let mut messages = Vec::new();
        for _ in 0..6 { schedule_restart(&mut stream, "a", "stream stopped (code 1)"); messages.push(stream.error.clone()); delays(&mut stream); }
        assert_eq!(messages, ["stream stopped (code 1), restarting in 2s", "stream stopped (code 1), restarting in 5s", "stream stopped (code 1), restarting in 10s", "stream stopped (code 1), restarting in 30s", "stream stopped (code 1), restarting in 30s", "stream stopped (code 1), restarting in 30s"]);
        stream.started_at = Instant::now().checked_sub(Duration::from_secs(61));
        schedule_restart(&mut stream, "a", "stream stopped (code 1)");
        assert_eq!(stream.error, "stream stopped (code 1), restarting in 2s");
    }

    #[test]
    fn a_cloud_output_that_keeps_failing_is_left_out() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let _guard = runtime.enter();
        let mut stream = Stream { cloud_output: true, ..Stream::default() };
        schedule_restart(&mut stream, "a", "stream stopped (code 1)");
        assert!(stream.cloud_error.is_empty(), "one failure can be anything");
        schedule_restart(&mut stream, "a", "stream stopped (code 1)");
        assert_eq!(stream.cloud_error, "the cloud stream could not be published, streaming locally only");
        stream.cloud_error.clear();
        stream.encoder = "AV1 · VA-API".into();
        schedule_restart(&mut stream, "a", "stream stopped");
        assert!(stream.cloud_error.contains("AV1 needs the RTSP port"));
        // Local-only streams never blame the cloud.
        let mut local = Stream::default();
        for _ in 0..4 { schedule_restart(&mut local, "b", "stream stopped (code 1)"); }
        assert!(local.cloud_error.is_empty());
    }

    #[test]
    fn a_busy_camera_is_named_in_the_error() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let _guard = runtime.enter();
        let mut stream = Stream { hint: "the camera is in use by another program (OBS?)".into(), ..Stream::default() };
        schedule_restart(&mut stream, "a", "stream stopped (code 183)");
        assert_eq!(stream.error, "the camera is in use by another program (OBS?), restarting in 2s");
        assert!(stream.hint.is_empty());
    }

    #[test]
    fn encoders_are_picked_by_setting_with_automatic_fallback() {
        let encoder = |kind: Kind, codec: Codec| Encoder { kind, codec, device: None, env: Default::default(), label: format!("{kind:?}") };
        let list = [encoder(Kind::Nvenc, Codec::H264), encoder(Kind::Software, Codec::H264), encoder(Kind::Nvenc, Codec::Av1)];
        assert_eq!(pick_encoder(&list, "auto", Codec::H264).unwrap().kind, Kind::Nvenc);
        assert_eq!(pick_encoder(&list, "software", Codec::H264).unwrap().kind, Kind::Software);
        assert_eq!(pick_encoder(&list, "software", Codec::Av1).unwrap().kind, Kind::Nvenc, "an encoder that cannot do the codec falls back to automatic");
        assert!(pick_encoder(&list, "auto", Codec::H265).is_none());
    }

    #[test]
    fn the_worker_config_is_private_to_the_owner() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("streambot-webcam-private-{}", uuid::Uuid::new_v4())).join("run");
        create_private_dir(&dir).unwrap();
        let file = dir.join("worker-a.json");
        write_private_file(&file, b"{}").unwrap();
        assert_eq!((std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, std::fs::metadata(&file).unwrap().permissions().mode() & 0o777), (0o700, 0o600));
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }
}
