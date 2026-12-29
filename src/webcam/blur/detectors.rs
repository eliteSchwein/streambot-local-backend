use super::{
    rknn::Rknn,
    tracking::{Box2, Detection, Kind, merge, nms},
    xdna,
};
use anyhow::{Context, Result, ensure};
use opencv::{
    core::{self, Mat, Rect, Scalar, Size},
    imgproc,
    prelude::*,
};
use ort::{
    environment::Environment,
    ep::{self, ExecutionProvider},
    session::{Session, builder::SessionBuilder},
    value::Tensor,
};
use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
    time::{Duration, Instant},
};

/// A face below `FACE_START` only continues one that is already tracked. In a picture without people YuNet finds 1.3
/// "faces" from 0.35, 0.6 from 0.45 and 0.1 from 0.60; of the real faces it finds 98, 98 and 97 %.
const FACE_THRESHOLD: f32 = 0.45;
const FACE_START: f32 = 0.60;
const PLATE_THRESHOLD: f32 = 0.30;
/// The own 8-bit model for XDNA1 gives plates and false hits more confidence than the others. Its confidence has few
/// steps: many false hits are exactly at 0.50, the next step is usually 0.73.
const XDNA1_PLATE_THRESHOLD: f32 = 0.55;
/// European plates are wider than high, also with two lines. Seen at an angle they get narrower, 0.75 in the tests.
const PLATE_MIN_ASPECT: f32 = 0.6;

pub(super) fn wheel_capi(root: &Path) -> impl Iterator<Item = PathBuf> {
    std::fs::read_dir(root.join("venv/lib"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("python"))
        .map(|entry| entry.path().join("site-packages"))
}

/// Loads AMD's ONNX Runtime for this process. The detectors share one runtime, so this comes before the first
/// one is loaded. Without it they get the normal runtime, and the XDNA sessions report the missing provider.
pub(super) fn use_xdna_runtime(root: &Path) -> Result<()> {
    let library = xdna::runtime_library(root).context("AMD's ONNX Runtime is not installed")?;
    ort::init_from(&library)
        .map(drop)
        .with_context(|| format!("load ONNX Runtime ({})", library.display()))
}

fn init_ort(root: &Path) -> Result<Environment> {
    // ONNX Runtime allows one environment per process, so it is built once and shared.
    static ENVIRONMENT: OnceLock<Result<Environment, String>> = OnceLock::new();
    ENVIRONMENT
        .get_or_init(|| {
            let installed = root.join("lib/libonnxruntime.so");
            let path = std::env::var_os("ORT_DYLIB_PATH")
                .map(PathBuf::from)
                .or_else(|| installed.exists().then_some(installed))
                .or_else(|| {
                    wheel_capi(root).find_map(|dir| {
                        std::fs::read_dir(dir.join("onnxruntime/capi"))
                            .ok()?
                            .flatten()
                            .find(|entry| {
                                entry
                                    .file_name()
                                    .to_string_lossy()
                                    .starts_with("libonnxruntime.so")
                            })
                            .map(|entry| entry.path())
                    })
                })
                .unwrap_or_else(|| PathBuf::from("libonnxruntime.so"));
            ort::init_from(&path)
                .map_err(|error| error.to_string())
                .and_then(|builder| builder.build().map_err(|error| error.to_string()))
                .map_err(|error| format!("load ONNX Runtime ({}): {error}", path.display()))
        })
        .clone()
        .map_err(|error| anyhow::anyhow!("{error}"))
}

/// Half of the CPU threads, the rest is for the encoder and everything else.
pub(super) fn session_builder(environment: &Environment) -> Result<SessionBuilder> {
    let threads = std::thread::available_parallelism().map_or(1, |count| (count.get() / 2).max(1));
    Session::builder(environment)?
        .with_intra_threads(threads)
        .map_err(|error| anyhow::anyhow!("{error}"))
}

fn session(model: &Path, root: &Path, gpu: bool) -> Result<(Session, &'static str)> {
    let environment = init_ort(root)?;
    let build = |provider: Option<ep::ExecutionProviderDispatch>| -> Result<Session> {
        let mut builder = session_builder(&environment)?;
        if let Some(provider) = provider {
            builder = builder
                .with_execution_providers([provider.error_on_failure()])
                .map_err(|error| anyhow::anyhow!("{error}"))?;
        }
        Ok(builder.commit_from_file(model)?)
    };

    if gpu {
        let cuda = ep::CUDA::default();
        let rocm = ep::ROCm::default();
        let migraphx = ep::MIGraphX::default();
        let openvino = ep::OpenVINO::default().with_device_type("GPU");
        for (available, name, provider) in [
            (ep::CUDA::is_available(), "CUDA", cuda.build()),
            (ep::ROCm::is_available(), "ROCm", rocm.build()),
            (ep::MIGraphX::is_available(), "MIGraphX", migraphx.build()),
            (ep::OpenVINO::is_available(), "OpenVINO", openvino.build()),
        ] {
            if available.unwrap_or(false) {
                match build(Some(provider)) {
                    Ok(session) => return Ok((session, name)),
                    Err(error) => eprintln!("blur worker: {name} session failed: {error:#}"),
                }
            }
        }
    }
    Ok((build(None)?, ""))
}

pub(super) fn tiles(size: Size) -> Vec<Rect> {
    let side = size.width.min(size.height);
    let long = size.width.max(size.height);
    if i64::from(long) * 5 <= i64::from(side) * 6 {
        return vec![Rect::new(0, 0, size.width, size.height)];
    }
    let count = (long - 1) / side + 1;
    (0..count)
        .map(|index| {
            let start = ((i64::from(long - side) * i64::from(index)) / i64::from(count - 1)) as i32;
            if size.width >= size.height {
                Rect::new(start, 0, side, side)
            } else {
                Rect::new(0, start, side, side)
            }
        })
        .collect()
}

fn resized_tile(
    frame: &Mat,
    tile: Rect,
    size: usize,
    centered: bool,
) -> Result<(Mat, f32, f32, f32)> {
    let size = i32::try_from(size)?;
    let ratio = (size as f32 / tile.width as f32).min(size as f32 / tile.height as f32);
    let scale = |extent: i32| {
        let pixels = extent as f32 * ratio;
        (if centered {
            pixels.round()
        } else {
            pixels.floor()
        } as i32)
            .clamp(1, size)
    };
    let (width, height) = (scale(tile.width), scale(tile.height));
    let (x, y) = if centered {
        ((size - width) / 2, (size - height) / 2)
    } else {
        (0, 0)
    };
    let fill = if centered { 114.0 } else { 0.0 };
    let crop = Mat::roi(frame, tile)?;
    let mut canvas = Mat::new_rows_cols_with_default(size, size, core::CV_8UC3, Scalar::all(fill))?;
    let mut dst = Mat::roi_mut(&mut canvas, Rect::new(x, y, width, height))?;
    imgproc::resize(
        &crop,
        &mut dst,
        Size::new(width, height),
        0.0,
        0.0,
        if centered {
            imgproc::INTER_LINEAR
        } else {
            imgproc::INTER_AREA
        },
    )?;
    Ok((canvas, ratio, x as f32, y as f32))
}

fn tensor(image: &Mat, size: usize, rgb: bool) -> Result<Tensor<f32>> {
    let pixels = image.data_bytes()?;
    let count = size * size;
    let mut data = vec![0.0; count * 3];
    for (index, pixel) in pixels.as_chunks::<3>().0.iter().enumerate() {
        for channel in 0..3 {
            data[channel * count + index] = if rgb {
                f32::from(pixel[2 - channel]) / 255.0
            } else {
                f32::from(pixel[channel])
            };
        }
    }
    Ok(Tensor::from_array(([1, 3, size, size], data))?)
}

fn yunet(outputs: &[&[f32]], size: usize) -> Result<Vec<Detection>> {
    ensure!(outputs.len() >= 9, "YuNet returned too few output tensors");
    let mut found = Vec::new();
    for (index, stride) in [8, 16, 32].into_iter().enumerate() {
        let cols = size / stride;
        let count = cols * cols;
        let (classes, objects, bounds) = (outputs[index], outputs[index + 3], outputs[index + 6]);
        ensure!(
            classes.len() == count && objects.len() == count && bounds.len() == count * 4,
            "unexpected YuNet output dimensions for stride {stride}"
        );
        for anchor in 0..count {
            let score = (classes[anchor].clamp(0.0, 1.0) * objects[anchor].clamp(0.0, 1.0)).sqrt();
            if !score.is_finite() || score < FACE_THRESHOLD {
                continue;
            }
            let stride = stride as f32;
            let [x, y, w, h] = <[f32; 4]>::try_from(&bounds[4 * anchor..4 * anchor + 4])?;
            let (cx, cy) = (
                ((anchor % cols) as f32 + x) * stride,
                ((anchor / cols) as f32 + y) * stride,
            );
            let (w, h) = (w.exp() * stride * 0.5, h.exp() * stride * 0.5);
            ensure!(
                [cx, cy, w, h].into_iter().all(f32::is_finite),
                "non-finite YuNet detection"
            );
            found.push(Detection {
                bounds: Box2::new(cx - w, cy - h, cx + w, cy + h),
                confidence: Some(score),
                weak: score < FACE_START,
            });
        }
    }
    Ok(nms(found, 0.3))
}

/// The plate models for NPUs end before the box calculation, which AMD's compiler cannot handle: for each stride 16
/// weights per side and cell for its distance to the edge of the plate, then the score.
fn yolo_plates(outputs: &[&[f32]], size: usize) -> Result<Vec<Detection>> {
    const STEPS: usize = 16;
    ensure!(outputs.len() == 6, "unexpected number of plate outputs");
    let mut found = Vec::new();
    for (pair, stride) in outputs.as_chunks::<2>().0.iter().zip([8, 16, 32]) {
        let [distances, scores] = pair;
        let cols = size / stride;
        let count = cols * cols;
        ensure!(
            distances.len() == count * 4 * STEPS && scores.len() == count,
            "unexpected plate output dimensions for stride {stride}"
        );
        for cell in 0..count {
            let score = 1.0 / (1.0 + (-scores[cell]).exp());
            if !score.is_finite() || score < PLATE_THRESHOLD {
                continue;
            }
            // The average of the steps, weighted by their softmax.
            let distance = |side: usize| {
                let weight = |step: usize| distances[(side * STEPS + step) * count + cell];
                let largest = (0..STEPS).map(weight).fold(f32::NEG_INFINITY, f32::max);
                let (sum, total) = (0..STEPS).fold((0.0, 0.0), |(sum, total), step| {
                    let weight = (weight(step) - largest).exp();
                    (sum + weight * step as f32, total + weight)
                });
                sum / total
            };
            let (x, y) = ((cell % cols) as f32 + 0.5, (cell / cols) as f32 + 0.5);
            let stride = stride as f32;
            let [left, top, right, bottom] = [
                x - distance(0),
                y - distance(1),
                x + distance(2),
                y + distance(3),
            ]
            .map(|edge| edge * stride);
            ensure!(
                [left, top, right, bottom].into_iter().all(f32::is_finite),
                "non-finite plate detection"
            );
            found.push(Detection {
                bounds: Box2::new(left, top, right, bottom),
                confidence: Some(score),
                weak: false,
            });
        }
    }
    // The same overlap as in the complete model.
    Ok(nms(found, 0.45))
}

pub(super) trait Detector {
    fn name(&self) -> &'static str;
    fn device(&self) -> &str {
        ""
    }
    fn detect(&mut self, frame: &Mat) -> Result<Vec<Detection>>;
}

struct Onnx {
    session: Session,
    size: usize,
    kind: Kind,
    name: &'static str,
    device: &'static str,
}

impl Onnx {
    fn new(model: &Path, root: &Path, kind: Kind, gpu: bool) -> Result<Self> {
        let (session, device) = session(model, root, gpu)?;
        let name = if device.is_empty() { "cpu" } else { "gpu" };
        Self::from_session(session, kind, name, device)
    }

    fn xdna(model: &xdna::Model, root: &Path, kind: Kind, accelerator: &str) -> Result<Self> {
        let generation = xdna::Generation::parse(accelerator)
            .context("no supported NPU found or its runtime is not installed")?;
        let session = xdna::session(&init_ort(root)?, model, root, generation, kind)?;
        let mut detector = Self::from_session(session, kind, "xdna", generation.label())?;
        // An NPU that computes nonsense would leave faces and plates visible without any error.
        let confidence = detector.find_drawing()?;
        eprintln!(
            "blur worker: {} finds the test {} ({confidence:.2})",
            generation.label(),
            kind.name()
        );
        Ok(detector)
    }

    fn from_session(
        session: Session,
        kind: Kind,
        name: &'static str,
        device: &'static str,
    ) -> Result<Self> {
        let shape = session
            .inputs()
            .first()
            .and_then(|input| input.dtype().tensor_shape())
            .context("model has no tensor input")?;
        ensure!(
            shape.len() == 4 && shape[2] == shape[3],
            "model input is not a square NCHW tensor"
        );
        let fallback = if kind == Kind::Face { 640 } else { 384 };
        let size = if shape[2] > 0 {
            usize::try_from(shape[2])?
        } else {
            fallback
        };
        ensure!(
            (32..=2048).contains(&size) && (kind != Kind::Face || size % 32 == 0),
            "unsupported model input size {size}"
        );
        Ok(Self {
            session,
            size,
            kind,
            name,
            device,
        })
    }

    /// The confidence of what `drawing` shows; an error when it is not found where it is.
    fn find_drawing(&mut self) -> Result<f32> {
        let (image, place) = drawing(self.kind)?;
        self.confidence_at(&image, place)?
            .with_context(|| format!("the NPU does not find the test {}", self.kind.name()))
    }

    fn confidence_at(&mut self, image: &Mat, place: Box2) -> Result<Option<f32>> {
        Ok(self
            .detect(image)?
            .iter()
            .filter(|found| found.bounds.iou(place) > 0.4)
            .filter_map(|found| found.confidence)
            .max_by(f32::total_cmp))
    }

    fn raw_outputs(&mut self, frame: &Mat) -> Result<Vec<Vec<f32>>> {
        let outputs = self.session.run(ort::inputs![tensor(
            frame,
            self.size,
            self.kind == Kind::Plate
        )?])?;
        (0..outputs.len())
            .map(|index| Ok(outputs[index].try_extract_tensor::<f32>()?.1.to_vec()))
            .collect()
    }

    fn detect_faces(
        &mut self,
        frame: &Mat,
        size: Size,
        tiles: Vec<Rect>,
    ) -> Result<Vec<Detection>> {
        let mut found = Vec::new();
        // The models of the NPU are less exact at a tile border, and the NPU has the time to look at the whole picture.
        if self.name == "xdna" && tiles.len() > 1 {
            let whole = self.tile(frame, Rect::new(0, 0, size.width, size.height))?;
            found.extend(whole.into_iter().map(|face| (face, false)));
        }
        for tile in tiles {
            let faces = self.tile(frame, tile)?;
            found.extend(
                faces
                    .into_iter()
                    .map(|face| (face, is_cut(face.bounds, tile, size))),
            );
        }
        Ok(merge(found))
    }

    fn tile(&mut self, frame: &Mat, tile: Rect) -> Result<Vec<Detection>> {
        let plate = self.kind == Kind::Plate;
        let (canvas, ratio, x, y) = resized_tile(frame, tile, self.size, plate)?;
        let input = tensor(&canvas, self.size, plate)?;
        let outputs = self.session.run(ort::inputs![input])?;
        ensure!(outputs.len() != 0, "detector returned no output");
        let values = |count| {
            (0..count)
                .map(|index| {
                    outputs[index]
                        .try_extract_tensor::<f32>()
                        .map(|(_, values)| values)
                })
                .collect::<Result<Vec<_>, _>>()
        };
        let mut detections = if plate && outputs.len() > 1 {
            let mut found = yolo_plates(&values(outputs.len())?, self.size)?;
            for Detection { bounds, .. } in &mut found {
                *bounds = Box2::new(bounds.x1 - x, bounds.y1 - y, bounds.x2 - x, bounds.y2 - y);
            }
            found
        } else if plate {
            let (_, rows) = outputs[0].try_extract_tensor::<f32>()?;
            ensure!(rows.len() % 7 == 0, "unexpected plate model outputs");
            rows.as_chunks::<7>().0.iter()
                .filter(|row| {
                    row[6] >= PLATE_THRESHOLD && row.iter().all(|value| value.is_finite())
                })
                .map(|row| Detection {
                    bounds: Box2::new(row[1] - x, row[2] - y, row[3] - x, row[4] - y),
                    confidence: Some(row[6]),
                    weak: false,
                })
                .collect()
        } else {
            // ONNX and RKNN export cls, obj and bbox in stride groups.
            ensure!(outputs.len() >= 9, "missing YuNet output tensors");
            yunet(&values(9)?, self.size)?
        };
        if plate && self.device == xdna::Generation::Xdna1.label() {
            detections.retain(|found| found.confidence >= Some(XDNA1_PLATE_THRESHOLD));
        }
        map_to_frame(&mut detections, tile, ratio);
        Ok(detections)
    }
}

/// Where the detector puts the box in `drawn_face`.
const DRAWN_FACE: Box2 = Box2 {
    x1: 212.0,
    y1: 200.0,
    x2: 426.0,
    y2: 460.0,
};

/// A simple drawing (640x640) that YuNet takes for a face: a test image without a real person.
fn drawn_face() -> Result<Mat> {
    let mut image = Mat::new_rows_cols_with_default(
        640,
        640,
        core::CV_8UC3,
        Scalar::new(110.0, 120.0, 90.0, 0.0),
    )?;
    // Center, half axes and BGR color: hair, face, eyes with pupils and brows, nose, mouth.
    let shapes = [
        ((320, 269), (128, 166), (40, 50, 70)),
        ((320, 320), (109, 147), (140, 170, 215)),
        ((275, 294), (20, 10), (240, 240, 240)),
        ((365, 294), (20, 10), (240, 240, 240)),
        ((275, 294), (9, 10), (40, 40, 50)),
        ((365, 294), (9, 10), (40, 40, 50)),
        ((275, 269), (26, 5), (40, 50, 70)),
        ((365, 269), (26, 5), (40, 50, 70)),
        ((320, 346), (12, 22), (115, 145, 190)),
        ((320, 397), (38, 10), (90, 80, 170)),
    ];
    for (center, axes, (blue, green, red)) in shapes {
        imgproc::ellipse(
            &mut image,
            center.into(),
            axes.into(),
            0.0,
            0.0,
            360.0,
            Scalar::new(f64::from(blue), f64::from(green), f64::from(red), 0.0),
            imgproc::FILLED,
            imgproc::LINE_8,
            0,
        )?;
    }
    Ok(image)
}

/// The plate in `drawn_plate`.
const DRAWN_PLATE: Box2 = Box2 {
    x1: 230.0,
    y1: 430.0,
    x2: 410.0,
    y2: 470.0,
};

/// The back of a car (640x640), simple but with a readable number plate.
fn drawn_plate() -> Result<Mat> {
    let color = |blue: i32, green: i32, red: i32| {
        Scalar::new(f64::from(blue), f64::from(green), f64::from(red), 0.0)
    };
    let mut image = Mat::new_rows_cols_with_default(640, 640, core::CV_8UC3, color(120, 125, 120))?;
    // Corners (the second one included) and BGR color: body, window, lights, bumper, plate with its frame.
    let shapes = [
        ((60, 120), (580, 560), (60, 50, 45)),
        ((130, 140), (510, 290), (35, 30, 28)),
        ((70, 330), (170, 390), (40, 40, 190)),
        ((470, 330), (570, 390), (40, 40, 190)),
        ((60, 500), (580, 560), (30, 30, 30)),
        ((227, 427), (413, 473), (20, 20, 20)),
        ((230, 430), (410, 470), (235, 235, 235)),
    ];
    for ((left, top), (right, bottom), (blue, green, red)) in shapes {
        imgproc::rectangle(
            &mut image,
            Rect::new(left, top, right - left + 1, bottom - top + 1),
            color(blue, green, red),
            imgproc::FILLED,
            imgproc::LINE_8,
            0,
        )?;
    }
    let (text, font, scale) = ("AB 1234", imgproc::FONT_HERSHEY_DUPLEX, 0.99);
    let size = imgproc::get_text_size(text, font, scale, 1, &mut 0)?;
    imgproc::put_text(
        &mut image,
        text,
        core::Point::new(320 - size.width / 2, 430 + (40 + size.height) / 2),
        font,
        scale,
        color(20, 20, 20),
        1,
        imgproc::LINE_8,
        false,
    )?;
    Ok(image)
}

/// A test image for the detector and where it has to find something.
fn drawing(kind: Kind) -> Result<(Mat, Box2)> {
    Ok(match kind {
        Kind::Face => (drawn_face()?, DRAWN_FACE),
        Kind::Plate => (drawn_plate()?, DRAWN_PLATE),
    })
}

/// Compares a model on the NPU with the same model on the CPU, for `scripts/test_xdna.sh`.
pub(super) fn compare(kind: Kind, npu: Session, cpu: Session) -> Result<String> {
    let (image, _) = drawing(kind)?;
    let measure = |session, name| -> Result<_> {
        let mut detector = Onnx::from_session(session, kind, name, "")?;
        let raw = detector.raw_outputs(&image)?;
        let confidence = detector
            .find_drawing()
            .map_or("not found".to_owned(), |confidence| {
                format!("{confidence:.2}")
            });
        let mut times = Vec::new();
        for _ in 0..40 {
            let started = Instant::now();
            detector.detect(&image)?;
            times.push(started.elapsed().as_secs_f64() * 1000.0);
        }
        times.sort_by(f64::total_cmp);
        Ok((raw, confidence, times[times.len() / 2]))
    };
    let (npu, npu_confidence, npu_ms) = measure(npu, "xdna")?;
    let (cpu, cpu_confidence, cpu_ms) = measure(cpu, "cpu")?;
    // Average deviation of each output, relative to its largest value.
    let deviations: Vec<String> = npu
        .iter()
        .zip(&cpu)
        .map(|(npu, cpu)| {
            let squares: f32 = npu.iter().zip(cpu).map(|(a, b)| (a - b).powi(2)).sum();
            let largest = cpu.iter().fold(0.1_f32, |max, value| max.max(value.abs()));
            format!(
                "{:.3}",
                (squares / cpu.len().max(1) as f32).sqrt() / largest
            )
        })
        .collect();
    Ok(format!(
        "test {}: NPU {npu_confidence}, CPU {cpu_confidence}; one detection: NPU {npu_ms:.1} ms, CPU {cpu_ms:.1} ms; deviation {}",
        kind.name(),
        deviations.join(" ")
    ))
}

/// Lets several filters detect at the same time without a pause, for `scripts/test_xdna.sh`. `name` says where one runs.
pub(super) fn run_together(
    filters: Vec<(Kind, Session, &'static str)>,
    duration: Duration,
) -> Result<String> {
    let run = |kind: Kind, session, name| -> Result<String> {
        let mut detector = Onnx::from_session(session, kind, name, "")?;
        let (image, place) = drawing(kind)?;
        let (mut times, mut missed, mut lowest) = (Vec::new(), 0, f32::INFINITY);
        let end = Instant::now() + duration;
        while Instant::now() < end {
            let started = Instant::now();
            let confidence = detector.confidence_at(&image, place)?;
            times.push(started.elapsed().as_secs_f64() * 1000.0);
            match confidence {
                Some(confidence) => lowest = lowest.min(confidence),
                None => missed += 1,
            }
        }
        times.sort_by(f64::total_cmp);
        Ok(format!(
            "{} on {name}: {:.1} ms, slowest {:.1} ms, {:.1} per second, missed {missed} of {}, lowest confidence {lowest:.2}",
            kind.name(),
            times[times.len() / 2],
            times[times.len() - 1],
            times.len() as f64 / duration.as_secs_f64(),
            times.len()
        ))
    };
    let (started, cpu_before) = (Instant::now(), cpu_seconds());
    let results: Vec<Result<String>> = std::thread::scope(|scope| {
        let threads: Vec<_> = filters
            .into_iter()
            .map(|(kind, session, name)| scope.spawn(move || run(kind, session, name)))
            .collect();
        threads
            .into_iter()
            .map(|thread| {
                thread
                    .join()
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("detection crashed")))
            })
            .collect()
    });
    let cores = (cpu_seconds() - cpu_before) / started.elapsed().as_secs_f64();
    let results: Vec<String> = results
        .into_iter()
        .map(|result| result.unwrap_or_else(|error| format!("failed: {error:#}")))
        .collect();
    Ok(format!(
        "{}; {cores:.1} CPU cores in use",
        results.join(" | ")
    ))
}

/// The CPU time this process has used so far.
fn cpu_seconds() -> f64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: getrusage only writes to the struct, and all zeroes is a valid one if it fails.
    let usage = unsafe {
        libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr());
        usage.assume_init()
    };
    let seconds = |time: libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 / 1e6;
    seconds(usage.ru_utime) + seconds(usage.ru_stime)
}

/// Whether a box ends at a border of the tile that is not the edge of the picture.
pub(super) fn is_cut(bounds: Box2, tile: Rect, frame: Size) -> bool {
    const MARGIN: f32 = 0.02;
    let margin = MARGIN * tile.width.max(tile.height) as f32;
    let (right, bottom) = (tile.x + tile.width, tile.y + tile.height);
    (tile.x > 0 && bounds.x1 < tile.x as f32 + margin)
        || (tile.y > 0 && bounds.y1 < tile.y as f32 + margin)
        || (right < frame.width && bounds.x2 > right as f32 - margin)
        || (bottom < frame.height && bounds.y2 > bottom as f32 - margin)
}

/// At the left and right edge of the picture only a part of the plate can be visible.
fn has_plate_shape(bounds: Box2, frame_width: f32) -> bool {
    let cut = bounds.x1 <= 2.0 || bounds.x2 >= frame_width - 2.0;
    cut || bounds.x2 - bounds.x1 >= PLATE_MIN_ASPECT * (bounds.y2 - bounds.y1)
}

fn map_to_frame(detections: &mut [Detection], tile: Rect, ratio: f32) {
    for detection in detections {
        let rect = &mut detection.bounds;
        let (x, y) = (tile.x as f32, tile.y as f32);
        *rect = Box2::new(
            rect.x1 / ratio + x,
            rect.y1 / ratio + y,
            rect.x2 / ratio + x,
            rect.y2 / ratio + y,
        );
    }
}

impl Detector for Onnx {
    fn name(&self) -> &'static str {
        self.name
    }
    fn device(&self) -> &str {
        self.device
    }
    fn detect(&mut self, frame: &Mat) -> Result<Vec<Detection>> {
        let size = frame.size()?;
        let tiles = tiles(size);
        if self.kind == Kind::Face {
            return self.detect_faces(frame, size, tiles);
        }
        let mut found = Vec::new();
        for tile in tiles {
            found.extend(self.tile(frame, tile)?);
        }
        if found.is_empty() {
            let side = (size.width.min(size.height) as f32 * 0.7) as i32;
            if side >= 320 {
                let step_x = ((size.width - side) as f32 / (side as f32 * 0.65))
                    .ceil()
                    .max(1.0) as i32;
                let step_y = ((size.height - side) as f32 / (side as f32 * 0.65))
                    .ceil()
                    .max(1.0) as i32;
                for row in 0..=step_y {
                    for col in 0..=step_x {
                        let tile = Rect::new(
                            col * (size.width - side) / step_x,
                            row * (size.height - side) / step_y,
                            side,
                            side,
                        );
                        found.extend(self.tile(frame, tile)?);
                    }
                }
            }
        }
        found.retain_mut(|detection| {
            let box2 = &mut detection.bounds;
            box2.x1 = box2.x1.clamp(0.0, size.width as f32);
            box2.x2 = box2.x2.clamp(0.0, size.width as f32);
            box2.y1 = box2.y1.clamp(0.0, size.height as f32);
            box2.y2 = box2.y2.clamp(0.0, size.height as f32);
            box2.x2 - box2.x1 >= 5.0
                && box2.y2 - box2.y1 >= 3.0
                && has_plate_shape(*box2, size.width as f32)
        });
        Ok(nms(found, 0.45))
    }
}

impl Detector for Rknn {
    fn name(&self) -> &'static str {
        "rknn"
    }
    fn detect(&mut self, frame: &Mat) -> Result<Vec<Detection>> {
        let mut result = Vec::new();
        let size = frame.size()?;
        for tile in tiles(size) {
            let (mut canvas, ratio, ..) = resized_tile(frame, tile, 640, false)?;
            let outputs = self.infer(canvas.data_bytes_mut()?)?;
            let outputs: Vec<_> = outputs.iter().map(Vec::as_slice).collect();
            let mut detections = yunet(&outputs, 640)?;
            map_to_frame(&mut detections, tile, ratio);
            result.extend(
                detections
                    .into_iter()
                    .map(|face| (face, is_cut(face.bounds, tile, size))),
            );
        }
        Ok(merge(result))
    }
}

/// The NPU models in the order they are tried.
fn xdna_models(kind: Kind, accelerator: &str) -> &'static [xdna::Model] {
    const FACES: [xdna::Model; 1] = [xdna::Model {
        file: "face_yunet_xdna.onnx",
        convolutions: 53,
    }];
    // XDNA1 only runs this format. Finds 98 % of the faces of the original model, all of the clear ones.
    const FACES_XDNA1: [xdna::Model; 1] = [xdna::Model {
        file: "face_yunet_xdna_xint8.onnx",
        convolutions: 53,
    }];
    const PLATES: [xdna::Model; 1] = [xdna::Model {
        file: "plate_640_xdna.onnx",
        convolutions: 185,
    }];
    // Finds 97 % of the plates of the original model, and all that are clearly visible.
    const PLATES_XDNA1: [xdna::Model; 1] = [xdna::Model {
        file: "plate_640_xdna_xint8.onnx",
        convolutions: 185,
    }];
    match kind {
        Kind::Face if accelerator == "xdna1" => &FACES_XDNA1,
        Kind::Face => &FACES,
        Kind::Plate if accelerator == "xdna1" => &PLATES_XDNA1,
        Kind::Plate => &PLATES,
    }
}

pub(super) fn load(
    kind: Kind,
    accelerator: &str,
    models: &Path,
) -> Result<(Box<dyn Detector>, Vec<String>)> {
    let root = models.parent().unwrap_or(models);
    let mut warnings = Vec::new();
    if xdna::is_requested(accelerator) {
        let filter = match kind {
            Kind::Face => "faces",
            Kind::Plate => "plates",
        };
        let models_to_try = xdna_models(kind, accelerator);
        let mut reasons = Vec::new();
        for model in models_to_try {
            match Onnx::xdna(model, root, kind, accelerator) {
                Ok(detector) => return Ok((Box::new(detector), warnings)),
                Err(error) => {
                    let reason = format!("{error:#}");
                    if !reasons.contains(&reason) {
                        reasons.push(reason);
                    }
                }
            }
        }
        warnings.push(format!(
            "xdna: {}; {filter} are detected on the CPU",
            reasons.join("; ")
        ));
    }
    if kind == Kind::Plate {
        let model = [models.join("plate_640.onnx"), models.join("plate.onnx")]
            .into_iter()
            .find(|model| model.is_file())
            .context("no license plate model installed")?;
        let detector = Onnx::new(&model, root, kind, accelerator == "gpu")?;
        if accelerator == "gpu" && detector.device().is_empty() {
            warnings.push("gpu: no usable GPU runtime, plates are detected on the CPU".into());
        }
        return Ok((Box::new(detector), warnings));
    }

    if let Some(device) = accelerator.strip_prefix("coral:").or_else(|| {
        (accelerator == "coral"
            || (accelerator == "auto" && models.join("face_coral_edgetpu.tflite").is_file()))
        .then_some("")
    }) {
        match super::coral::Coral::load(models, device) {
            Ok(detector) => return Ok((Box::new(detector), warnings)),
            Err(error) => warnings.push(format!("coral: {error:#}; using CPU for face detection")),
        }
    }
    if accelerator == "rknn" || (accelerator == "auto" && models.join("face_yunet.rknn").is_file())
    {
        match Rknn::load(&models.join("face_yunet.rknn")) {
            Ok(detector) => return Ok((Box::new(detector), warnings)),
            Err(error) => warnings.push(format!("rknn: {error:#}; using CPU for face detection")),
        }
    }
    let detector = Onnx::new(
        &models.join("face_yunet.onnx"),
        root,
        kind,
        accelerator == "gpu",
    )?;
    if accelerator == "gpu" && detector.device().is_empty() {
        warnings.push("gpu: no usable GPU runtime, faces are detected on the CPU".into());
    }
    Ok((Box::new(detector), warnings))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xdna1_only_gets_models_it_can_run() {
        let files = |kind, accelerator| -> Vec<&str> {
            xdna_models(kind, accelerator)
                .iter()
                .map(|model| model.file)
                .collect()
        };
        assert_eq!(files(Kind::Face, "xdna1"), ["face_yunet_xdna_xint8.onnx"]);
        assert_eq!(files(Kind::Face, "xdna2"), ["face_yunet_xdna.onnx"]);
        assert_eq!(files(Kind::Plate, "xdna1"), ["plate_640_xdna_xint8.onnx"]);
        assert_eq!(files(Kind::Plate, "xdna2"), ["plate_640_xdna.onnx"]);
    }

    #[test]
    fn narrow_boxes_are_no_plates_except_at_the_edge() {
        let shape = |x1: f32, x2: f32, height: f32| {
            has_plate_shape(Box2::new(x1, 100.0, x2, 100.0 + height), 1280.0)
        };
        assert!(shape(400.0, 610.0, 45.0), "one line");
        assert!(shape(400.0, 480.0, 100.0), "two lines, at an angle");
        assert!(!shape(400.0, 460.0, 200.0));
        assert!(shape(0.0, 20.0, 60.0) && shape(1260.0, 1280.0, 60.0));
    }

    #[test]
    fn plates_are_calculated_from_the_distances_to_their_edges() {
        const SIZE: usize = 64;
        let empty = |stride: usize| {
            let count = (SIZE / stride).pow(2);
            (vec![0.0; count * 64], vec![-10.0; count])
        };
        let mut outputs = [empty(8), empty(16), empty(32)];
        // Column 3, row 4 of the first stride: 2, 1, 3 and 1.5 cells to the left, top, right and bottom edge.
        let (count, cell) = (64, 4 * 8 + 3);
        let (distances, scores) = &mut outputs[0];
        for (side, steps) in [vec![2], vec![1], vec![3], vec![1, 2]].iter().enumerate() {
            for step in steps {
                distances[(side * 16 + step) * count + cell] = 50.0;
            }
        }
        scores[cell] = 2.0;
        // Its neighbour finds the same plate with less confidence.
        scores[cell + 1] = 1.0;
        for (side, step) in [3, 1, 2, 1].into_iter().enumerate() {
            distances[(side * 16 + step) * count + cell + 1] = 50.0;
        }
        let values: Vec<&[f32]> = outputs
            .iter()
            .flat_map(|(distances, scores)| [distances.as_slice(), scores.as_slice()])
            .collect();
        let found = yolo_plates(&values, SIZE).unwrap();
        assert_eq!(found.len(), 1);
        let Box2 { x1, y1, x2, y2 } = found[0].bounds;
        for (edge, expected) in [(x1, 12.0), (y1, 28.0), (x2, 52.0), (y2, 48.0)] {
            assert!(
                (edge - expected).abs() < 0.01,
                "{edge} instead of {expected}"
            );
        }
        assert!((found[0].confidence.unwrap() - 0.881).abs() < 0.001);
        assert!(yolo_plates(&values[..4], SIZE).is_err());
        assert!(yolo_plates(&values, SIZE * 2).is_err());
    }

    #[test]
    #[ignore = "needs ONNX Runtime (ORT_DYLIB_PATH)"]
    fn the_npu_models_find_the_drawn_face() {
        for file in ["face_yunet_xdna.onnx", "face_yunet_xdna_xint8.onnx"] {
            let model = Path::new("meta/webcam").join(file);
            let mut detector =
                Onnx::new(&model, Path::new("/nonexistent"), Kind::Face, false).unwrap();
            assert!(detector.find_drawing().unwrap() > 0.8);

            // In the middle of a wide picture, where a tile border cuts the face on each side.
            let mut wide =
                Mat::new_rows_cols_with_default(720, 1280, core::CV_8UC3, Scalar::all(90.0))
                    .unwrap();
            let place = Rect::new(320, 40, 640, 640);
            drawn_face()
                .unwrap()
                .copy_to(&mut Mat::roi_mut(&mut wide, place).unwrap())
                .unwrap();
            let expected = Box2::new(532.0, 240.0, 746.0, 500.0);
            for name in ["cpu", "xdna"] {
                detector.name = name;
                let found = detector.detect(&wide).unwrap();
                println!("{file} {name}: {found:?}");
                assert!(found.len() == 1 && found[0].bounds.iou(expected) > 0.7);
            }

            let session = || session(&model, Path::new("/nonexistent"), false).unwrap().0;
            let comparison = compare(Kind::Face, session(), session()).unwrap();
            println!("{comparison}");
            assert!(comparison.ends_with(&["0.000"; 12].join(" ")));
        }
    }

    #[test]
    #[ignore = "needs ONNX Runtime (ORT_DYLIB_PATH)"]
    fn the_npu_models_find_the_drawn_plate() {
        for file in ["plate_640_xdna.onnx", "plate_640_xdna_xint8.onnx"] {
            let model = Path::new("meta/webcam").join(file);
            let mut detector =
                Onnx::new(&model, Path::new("/nonexistent"), Kind::Plate, false).unwrap();
            let confidence = detector.find_drawing().unwrap();
            println!("{file}: {confidence}");
            // Well above the threshold, as the NPU rounds a little differently.
            assert!(confidence > 0.6);
        }
    }

    #[test]
    #[ignore = "needs ONNX Runtime (ORT_DYLIB_PATH)"]
    fn both_filters_can_be_measured_together() {
        let load = |file| {
            let model = Path::new("meta/webcam").join(file);
            session(&model, Path::new("/nonexistent"), false).unwrap().0
        };
        let filters = vec![
            (Kind::Face, load("face_yunet_xdna_xint8.onnx"), "CPU"),
            (Kind::Plate, load("plate_640_xdna_xint8.onnx"), "CPU"),
        ];
        let report = run_together(filters, Duration::from_secs(1)).unwrap();
        println!("{report}");
        assert!(report.starts_with("face on CPU: ") && report.contains(" | plate on CPU: "));
        assert_eq!(report.matches("missed 0 of ").count(), 2);
    }
}
