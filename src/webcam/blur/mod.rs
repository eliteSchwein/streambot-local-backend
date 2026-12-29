//! Native blur subprocess, supervised as part of the webcam's FFmpeg process group.
mod coral;
mod detectors;
mod rknn;
mod tracking;
mod xdna;

use anyhow::{Context, Result, bail, ensure};
use opencv::{
    core::{self, Mat, Point, Rect, Scalar, Size},
    imgproc,
    prelude::*,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    io::{self, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        mpsc::{SyncSender, TrySendError, sync_channel},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tracking::{Detection, Kind, Tracker};

#[derive(Deserialize)]
struct Config {
    width: i32,
    height: i32,
    faces: bool,
    plates: bool,
    blur_faces: bool,
    blur_plates: bool,
    show_detections: bool,
    face_accelerator: String,
    plate_accelerator: String,
    models_dir: PathBuf,
    capture_args: Vec<String>,
    encode_args: Vec<String>,
}

pub(super) use xdna::{REPORT_FILE as XDNA_REPORT_FILE, test as test_xdna};

/// Accelerator of a filter that finds XDNA1 taken by another one: the CPU, with a warning. Not an XDNA name, so a
/// worker without the NPU does not load AMD's runtime.
pub(super) const XDNA1_BUSY: &str = "busy:xdna1";

/// Where AMD's own XRT packages install to; distribution packages use the system library path.
const XRT_DIR: &str = "/opt/xilinx/xrt";

/// The installation prefix for `XILINX_XRT`: AMD's packages use `/opt`, distributions like Arch `/usr`.
pub(super) fn xrt_prefix() -> Option<&'static str> {
    [XRT_DIR, "/usr"]
        .into_iter()
        .find(|prefix| Path::new(prefix).join("lib/libxrt_core.so.2").exists())
}

pub(super) fn library_search_path(root: &Path, xdna: bool) -> Result<std::ffi::OsString> {
    let mut paths = vec![root.join("lib")];
    if xdna {
        let python = xdna::python_dir(root);
        paths.extend([
            Path::new(XRT_DIR).join("lib"),
            python.join("onnxruntime/capi"),
            python.join("voe/lib"),
        ]);
    }
    for site in detectors::wheel_capi(root) {
        paths.push(site.join("onnxruntime/capi"));
        paths.extend(
            std::fs::read_dir(site.join("nvidia"))
                .into_iter()
                .flatten()
                .flatten()
                .map(|name| name.path().join("lib")),
        );
    }
    paths.push(PathBuf::from("/opt/rocm/lib"));
    if let Some(inherited) = std::env::var_os("LD_LIBRARY_PATH") {
        paths.extend(std::env::split_paths(&inherited));
    }
    Ok(std::env::join_paths(paths)?)
}

fn status(value: Value) {
    eprintln!("STATUS {value}");
}

#[derive(Default)]
struct Health {
    latest: Option<(u64, Vec<Detection>)>,
    ready: bool,
    failed: bool,
}

#[derive(Default)]
struct Status {
    detectors: serde_json::Map<String, Value>,
    devices: serde_json::Map<String, Value>,
    warnings: Vec<String>,
    detection_fps: serde_json::Map<String, Value>,
}

impl Status {
    fn emit(&self) {
        status(json!({
            "state": "detecting", "detectors": self.detectors, "devices": self.devices,
            "warnings": self.warnings, "detection_fps": self.detection_fps,
        }));
    }
}

struct Worker {
    kind: Kind,
    sender: SyncSender<(u64, Arc<Mat>)>,
    health: Arc<Mutex<Health>>,
    thread: JoinHandle<()>,
}

impl Worker {
    fn start(
        kind: Kind,
        accelerator: String,
        models: PathBuf,
        reports: Arc<Mutex<Status>>,
    ) -> io::Result<Self> {
        let (sender, receiver) = sync_channel::<(u64, Arc<Mat>)>(1);
        let health = Arc::new(Mutex::new(Health::default()));
        let thread_health = health.clone();
        let thread = thread::Builder::new()
            .name(format!("blur-{}", kind.name()))
            .spawn(move || {
                let run = || -> Result<()> {
                    let (mut detector, warnings) = detectors::load(kind, &accelerator, &models)
                        .with_context(|| format!("failed to load the {} detector", kind.name()))?;
                    {
                        let mut state = reports.lock().unwrap();
                        state
                            .detectors
                            .insert(kind.name().into(), json!(detector.name()));
                        if !detector.device().is_empty() {
                            state
                                .devices
                                .insert(kind.name().into(), json!(detector.device()));
                        }
                        state.warnings.extend(warnings);
                        state.emit();
                    }
                    let mut started = Instant::now();
                    let mut runs = 0;
                    for (mut id, mut frame) in receiver.iter() {
                        // A detector consumes the latest available frame, with at most one waiting frame.
                        while let Ok((newer, latest)) = receiver.try_recv() {
                            id = newer;
                            frame = latest;
                        }
                        let boxes = detector
                            .detect(&frame)
                            .with_context(|| format!("{} detection failed", kind.name()))?;
                        {
                            let mut health = thread_health.lock().unwrap();
                            health.latest = Some((id, boxes));
                            health.ready = true;
                        }
                        runs += 1;
                        let elapsed = started.elapsed();
                        if elapsed >= Duration::from_secs(5) {
                            let mut state = reports.lock().unwrap();
                            state.detection_fps.insert(
                                kind.name().into(),
                                json!((runs as f64 / elapsed.as_secs_f64() * 10.0).round() / 10.0),
                            );
                            state.emit();
                            runs = 0;
                            started = Instant::now();
                        }
                    }
                    Ok(())
                };
                if let Err(error) = run() {
                    thread_health.lock().unwrap().failed = true;
                    status(json!({"state": "error", "error": format!("{error:#}")}));
                }
            })?;
        Ok(Self {
            kind,
            sender,
            health,
            thread,
        })
    }

    fn send(&self, id: u64, frame: Arc<Mat>) {
        if let Err(TrySendError::Disconnected(_)) = self.sender.try_send((id, frame)) {
            self.health.lock().unwrap().failed = true;
        }
    }
}

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn command(args: &[String]) -> Result<Command> {
    let (program, args) = args.split_first().context("missing FFmpeg command")?;
    let mut command = Command::new(program);
    command.args(args);
    Ok(command)
}

fn pixelate(frame: &mut Mat, rect: Rect) -> opencv::Result<()> {
    if rect.width < 2 || rect.height < 2 {
        return Ok(());
    }
    let blocks_x = (rect.width / 4).clamp(1, 10);
    let blocks_y = (blocks_x as f32 * rect.height as f32 / rect.width as f32)
        .round()
        .max(1.0) as i32;
    let mut area = Mat::roi_mut(frame, rect)?;
    let mut small = Mat::default();
    imgproc::resize(
        &area,
        &mut small,
        Size::new(blocks_x, blocks_y),
        0.0,
        0.0,
        imgproc::INTER_AREA,
    )?;
    imgproc::resize(
        &small,
        &mut area,
        Size::new(rect.width, rect.height),
        0.0,
        0.0,
        imgproc::INTER_NEAREST,
    )
}

fn label(frame: &mut Mat, text: &str, x: i32, y: i32, color: Scalar) -> opencv::Result<()> {
    let mut baseline = 0;
    let mut scale = (frame.cols().min(frame.rows()) as f64 / 960.0).clamp(0.35, 0.8);
    let mut size =
        imgproc::get_text_size(text, imgproc::FONT_HERSHEY_SIMPLEX, scale, 1, &mut baseline)?;
    if size.width > frame.cols() - 6 {
        scale *= f64::from(frame.cols() - 6) / f64::from(size.width);
        size =
            imgproc::get_text_size(text, imgproc::FONT_HERSHEY_SIMPLEX, scale, 1, &mut baseline)?;
    }
    let x = x.clamp(0, (frame.cols() - size.width - 6).max(0));
    let y = y.clamp(0, (frame.rows() - size.height - baseline - 6).max(0));
    let rect = Rect::new(
        x,
        y,
        (size.width + 6).min(frame.cols() - x),
        (size.height + baseline + 6).min(frame.rows() - y),
    );
    imgproc::rectangle(frame, rect, Scalar::all(25.0), -1, imgproc::LINE_8, 0)?;
    imgproc::put_text(
        frame,
        text,
        Point::new(x + 3, y + size.height + 3),
        imgproc::FONT_HERSHEY_SIMPLEX,
        scale,
        color,
        1,
        imgproc::LINE_AA,
        false,
    )
}

pub(crate) fn run(path: &OsStr) -> Result<()> {
    let config: Config = serde_json::from_slice(&std::fs::read(Path::new(path))?)?;
    ensure!(
        (16..=7680).contains(&config.width) && (16..=4320).contains(&config.height),
        "invalid blur frame dimensions"
    );
    ensure!(
        !config.blur_faces || config.faces,
        "face blur requires face detection"
    );
    ensure!(
        !config.blur_plates || config.plates,
        "plate blur requires plate detection"
    );
    let size = Size::new(config.width, config.height);
    let mut frame =
        Mat::new_rows_cols_with_default(size.height, size.width, core::CV_8UC3, Scalar::all(0.0))?;
    let mut initial = Status::default();
    let wants_xdna = |enabled: bool, accelerator: &str| enabled && xdna::is_requested(accelerator);
    if wants_xdna(config.faces, &config.face_accelerator)
        || wants_xdna(config.plates, &config.plate_accelerator)
    {
        initial.warnings.extend(xdna::raise_memlock());
        let root = config.models_dir.parent().unwrap_or(&config.models_dir);
        if let Err(error) = detectors::use_xdna_runtime(root) {
            initial.warnings.push(format!("xdna: {error:#}"));
        }
    }
    let reports = Arc::new(Mutex::new(initial));
    let mut workers = Vec::new();
    if config.faces {
        workers.push(Worker::start(
            Kind::Face,
            config.face_accelerator.clone(),
            config.models_dir.clone(),
            reports.clone(),
        )?);
    }
    if config.plates {
        workers.push(Worker::start(
            Kind::Plate,
            config.plate_accelerator.clone(),
            config.models_dir.clone(),
            reports,
        )?);
    }
    let mut tracker = Tracker::new(size);
    let mut capture = Process(
        command(&config.capture_args)?
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()?,
    );
    let mut encoder = Process(
        command(&config.encode_args)?
            .stdin(Stdio::piped())
            .spawn()?,
    );
    let frame_bytes = frame.data_bytes()?.len();
    let mut input = BufReader::with_capacity(
        frame_bytes,
        capture
            .0
            .stdout
            .take()
            .context("capture pipe is unavailable")?,
    );
    let mut output = BufWriter::with_capacity(
        frame_bytes,
        encoder
            .0
            .stdin
            .take()
            .context("encoder pipe is unavailable")?,
    );
    let mut frame_id = 0;
    let mut frames = 0;
    let mut started = Instant::now();
    status(json!({"state": "starting", "blur": config.blur_faces || config.blur_plates}));

    loop {
        if let Err(error) = input.read_exact(frame.data_bytes_mut()?) {
            output.flush()?;
            drop(output);
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline && encoder.0.try_wait()?.is_none() {
                std::thread::sleep(Duration::from_millis(20));
            }
            return Err(error).context("capture stopped before writing a complete frame");
        }
        frame_id += 1;
        if !workers.is_empty() {
            let shared = Arc::new(frame.try_clone()?);
            let mut detections = Vec::new();
            let mut fail_closed = false;
            let mut loading = false;
            let mut failed = false;
            for worker in &workers {
                worker.send(frame_id, shared.clone());
                let mut health = worker.health.lock().unwrap();
                let missing = health.failed || worker.thread.is_finished();
                let pending = !health.ready;
                let blur = match worker.kind {
                    Kind::Face => config.blur_faces,
                    Kind::Plate => config.blur_plates,
                };
                fail_closed |= blur && (missing || pending);
                failed |= missing;
                loading |= pending;
                if let Some((id, boxes)) = health.latest.take() {
                    detections.push((worker.kind, id, boxes));
                }
            }

            let tracked = tracker.update(&frame, frame_id, detections)?;
            if fail_closed {
                pixelate(&mut frame, Rect::new(0, 0, size.width, size.height))?;
            } else {
                for (kind, detection, _) in &tracked {
                    let blur = match kind {
                        Kind::Face => config.blur_faces,
                        Kind::Plate => config.blur_plates,
                    };
                    if blur
                        && let Some(rect) = detection.bounds.rect(size, kind.padding()) {
                            pixelate(&mut frame, rect)?;
                        }
                }
            }

            if config.show_detections {
                for (kind, detection, tracking) in &tracked {
                    let Some(rect) = detection.bounds.rect(size, kind.padding()) else {
                        continue;
                    };
                    let color = match kind {
                        Kind::Face => Scalar::new(80.0, 220.0, 80.0, 0.0),
                        Kind::Plate => Scalar::new(0.0, 190.0, 255.0, 0.0),
                    };
                    imgproc::rectangle(&mut frame, rect, color, 2, imgproc::LINE_8, 0)?;
                    let title = match detection.confidence {
                        Some(score) => {
                            format!("{} {:.0}%", kind.name().to_uppercase(), score * 100.0)
                        }
                        None if *tracking => "FACE TRACKING".into(),
                        None => "FACE PROFILE".into(),
                    };
                    label(&mut frame, &title, rect.x, rect.y, color)?;
                }
                let faces = tracked
                    .iter()
                    .filter(|(kind, _, _)| *kind == Kind::Face)
                    .count();
                let plates = tracked.len() - faces;
                let state = if failed {
                    "ERROR"
                } else if loading {
                    "LOADING"
                } else {
                    "ACTIVE"
                };
                label(
                    &mut frame,
                    &format!("AI DEBUG | {state} | FACE {faces} | PLATE {plates}"),
                    0,
                    0,
                    Scalar::all(255.0),
                )?;
            }
        }
        output
            .write_all(frame.data_bytes()?)
            .context("encoder stopped accepting frames")?;
        frames += 1;
        if started.elapsed() >= Duration::from_secs(5) {
            if encoder.0.try_wait()?.is_some() {
                bail!("blur encoder exited");
            }
            status(
                json!({"state": "streaming", "fps": (frames as f64 / started.elapsed().as_secs_f64() * 10.0).round() / 10.0}),
            );
            frames = 0;
            started = Instant::now();
        }
    }
}
