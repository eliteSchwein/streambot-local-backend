use super::{
    rknn::Rknn,
    tracking::{Box2, Detection, Kind, nms},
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
    session::Session,
    value::Tensor,
};
use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
};

const FACE_THRESHOLD: f32 = 0.35;
const PLATE_THRESHOLD: f32 = 0.30;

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

fn session(model: &Path, root: &Path, gpu: bool) -> Result<(Session, &'static str)> {
    let environment = init_ort(root)?;
    let threads = std::thread::available_parallelism().map_or(1, |count| (count.get() / 2).max(1));
    let build = |provider: Option<ep::ExecutionProviderDispatch>| -> Result<Session> {
        let mut builder = Session::builder(&environment)?
            .with_intra_threads(threads)
            .map_err(|error| anyhow::anyhow!("{error}"))?;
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
            });
        }
    }
    Ok(nms(found, 0.3))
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
        let session = xdna::session(&init_ort(root)?, model, root, generation)?;
        Self::from_session(session, kind, "xdna", generation.label())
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

    fn tile(&mut self, frame: &Mat, tile: Rect) -> Result<Vec<Detection>> {
        let plate = self.kind == Kind::Plate;
        let (canvas, ratio, x, y) = resized_tile(frame, tile, self.size, plate)?;
        let input = tensor(&canvas, self.size, plate)?;
        let outputs = self.session.run(ort::inputs![input])?;
        ensure!(outputs.len() != 0, "detector returned no output");
        let mut detections = if plate {
            let (_, rows) = outputs[0].try_extract_tensor::<f32>()?;
            ensure!(rows.len() % 7 == 0, "unexpected plate model outputs");
            rows.as_chunks::<7>().0.iter()
                .filter(|row| {
                    row[6] >= PLATE_THRESHOLD && row.iter().all(|value| value.is_finite())
                })
                .map(|row| Detection {
                    bounds: Box2::new(row[1] - x, row[2] - y, row[3] - x, row[4] - y),
                    confidence: Some(row[6]),
                })
                .collect()
        } else {
            // ONNX and RKNN export cls, obj and bbox in stride groups.
            ensure!(outputs.len() >= 9, "missing YuNet output tensors");
            let values = (0..9)
                .map(|index| {
                    outputs[index]
                        .try_extract_tensor::<f32>()
                        .map(|(_, values)| values)
                })
                .collect::<Result<Vec<_>, _>>()?;
            yunet(&values, self.size)?
        };
        map_to_frame(&mut detections, tile, ratio);
        Ok(detections)
    }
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
        let mut found = Vec::new();
        for tile in tiles(size) {
            found.extend(self.tile(frame, tile)?);
        }
        if self.kind == Kind::Plate {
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
                box2.x2 - box2.x1 >= 5.0 && box2.y2 - box2.y1 >= 3.0
            });
        }
        Ok(nms(found, 0.45))
    }
}

impl Detector for Rknn {
    fn name(&self) -> &'static str {
        "rknn"
    }
    fn detect(&mut self, frame: &Mat) -> Result<Vec<Detection>> {
        let mut result = Vec::new();
        for tile in tiles(frame.size()?) {
            let (mut canvas, ratio, ..) = resized_tile(frame, tile, 640, false)?;
            let outputs = self.infer(canvas.data_bytes_mut()?)?;
            let outputs: Vec<_> = outputs.iter().map(Vec::as_slice).collect();
            let mut detections = yunet(&outputs, 640)?;
            map_to_frame(&mut detections, tile, ratio);
            result.extend(detections);
        }
        Ok(nms(result, 0.45))
    }
}

/// The NPU models in the order they are tried.
fn xdna_models(kind: Kind, accelerator: &str) -> &'static [xdna::Model] {
    const FACES: [xdna::Model; 2] = [
        xdna::Model {
            file: "face_yunet_xdna.onnx",
            convolutions: 53,
        },
        // Finds a few faint faces less, but XDNA1 may only run this format.
        xdna::Model {
            file: "face_yunet_xdna_xint8.onnx",
            convolutions: 53,
        },
    ];
    // No XINT8 variant: it misses a fifth of the plates.
    const PLATES: [xdna::Model; 1] = [xdna::Model {
        file: "plate_640_xdna.onnx",
        convolutions: 186,
    }];
    match kind {
        Kind::Face if accelerator == "xdna1" => &FACES,
        Kind::Face => &FACES[..1],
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
        let mut reasons = Vec::new();
        for model in xdna_models(kind, accelerator) {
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
