//! TensorFlow Lite's native interpreter and the Coral external delegate.
use super::{
    detectors::{self, Detector},
    tracking::{Box2, Detection, merge},
};
use anyhow::{Context, Result, ensure};
use libloading::Library;
use opencv::{
    core::{Mat, Size},
    imgproc,
    prelude::*,
};
opencv::opencv_branch_4! {
    use opencv::{core::{self, Rect, Vector}, objdetect::CascadeClassifier};
    use std::path::PathBuf;
}
use std::{
    ffi::{CStr, CString, c_char, c_void},
    os::unix::ffi::OsStrExt,
    path::Path,
    ptr,
};

type Handle = *mut c_void;
type Delete = unsafe extern "C" fn(Handle);
type Invoke = unsafe extern "C" fn(Handle) -> i32;
type Tensor = unsafe extern "C" fn(Handle, i32) -> Handle;
type Count = unsafe extern "C" fn(Handle) -> i32;
type CopyInput = unsafe extern "C" fn(Handle, *const c_void, usize) -> i32;
type CopyOutput = unsafe extern "C" fn(Handle, *mut c_void, usize) -> i32;

pub(super) struct Coral {
    device: String,
    interpreter: Handle,
    model: Handle,
    options: Handle,
    delegate: Handle,
    delete_interpreter: Delete,
    delete_model: Delete,
    delete_options: Delete,
    delete_delegate: Delete,
    invoke: Invoke,
    input: Tensor,
    output: Tensor,
    copy_input: CopyInput,
    copy_output: CopyOutput,
    byte_size: unsafe extern "C" fn(Handle) -> usize,
    size: Size,
    outputs: [i32; 4],
    _profile: Profile,
    _tflite: Library,
    _edgetpu: Library,
}

opencv::opencv_branch_4! {
type Profile = Option<CascadeClassifier>;

fn profile_path(models: &Path) -> Option<PathBuf> {
    [
        models.join("haarcascade_profileface.xml"),
        PathBuf::from("/usr/share/opencv4/haarcascades/haarcascade_profileface.xml"),
    ].into_iter().find(|path| path.is_file())
}
}

opencv::opencv_branch_5! { type Profile = (); }

impl Coral {
    pub fn load(models: &Path, device: &str) -> Result<Self> {
        let model_path = CString::new(
            models
                .join("face_coral_edgetpu.tflite")
                .as_os_str()
                .as_bytes(),
        )?;
        let native_lib =
            std::env::var_os("TFLITE_C_LIBRARY").unwrap_or_else(|| "libtensorflowlite_c.so".into());
        let device_arg = CString::new(device)?;
        // These symbols use the public TensorFlow Lite and external delegate C ABIs.
        unsafe {
            let tflite =
                Library::new(native_lib).context("load the native TensorFlow Lite runtime")?;
            let edgetpu = Library::new("libedgetpu.so.1").context("load the Coral delegate")?;
            macro_rules! function {
                ($library:expr, $name:literal, $signature:ty) => {
                    *$library.get::<$signature>(concat!($name, "\0").as_bytes())?
                };
            }
            let model_from_file = function!(
                tflite,
                "TfLiteModelCreateFromFile",
                unsafe extern "C" fn(*const c_char) -> Handle
            );
            let create_options = function!(
                tflite,
                "TfLiteInterpreterOptionsCreate",
                unsafe extern "C" fn() -> Handle
            );
            let add_delegate = function!(
                tflite,
                "TfLiteInterpreterOptionsAddDelegate",
                unsafe extern "C" fn(Handle, Handle)
            );
            let create = function!(
                tflite,
                "TfLiteInterpreterCreate",
                unsafe extern "C" fn(Handle, Handle) -> Handle
            );
            let allocate = function!(tflite, "TfLiteInterpreterAllocateTensors", Invoke);
            let input_count = function!(tflite, "TfLiteInterpreterGetInputTensorCount", Count);
            let output_count = function!(tflite, "TfLiteInterpreterGetOutputTensorCount", Count);
            let ndim = function!(tflite, "TfLiteTensorNumDims", Count);
            let dim = function!(
                tflite,
                "TfLiteTensorDim",
                unsafe extern "C" fn(Handle, i32) -> i32
            );
            let datatype = function!(tflite, "TfLiteTensorType", Count);
            let name = function!(
                tflite,
                "TfLiteTensorName",
                unsafe extern "C" fn(Handle) -> *const c_char
            );
            let create_delegate = function!(
                edgetpu,
                "tflite_plugin_create_delegate",
                unsafe extern "C" fn(
                    *mut *const c_char,
                    *mut *const c_char,
                    usize,
                    Option<unsafe extern "C" fn(*const c_char)>,
                ) -> Handle
            );
            let mut native = Self {
                device: device.into(),
                interpreter: ptr::null_mut(),
                model: ptr::null_mut(),
                options: ptr::null_mut(),
                delegate: ptr::null_mut(),
                delete_interpreter: function!(tflite, "TfLiteInterpreterDelete", Delete),
                delete_model: function!(tflite, "TfLiteModelDelete", Delete),
                delete_options: function!(tflite, "TfLiteInterpreterOptionsDelete", Delete),
                delete_delegate: function!(edgetpu, "tflite_plugin_destroy_delegate", Delete),
                invoke: function!(tflite, "TfLiteInterpreterInvoke", Invoke),
                input: function!(tflite, "TfLiteInterpreterGetInputTensor", Tensor),
                output: function!(tflite, "TfLiteInterpreterGetOutputTensor", Tensor),
                copy_input: function!(tflite, "TfLiteTensorCopyFromBuffer", CopyInput),
                copy_output: function!(tflite, "TfLiteTensorCopyToBuffer", CopyOutput),
                byte_size: function!(
                    tflite,
                    "TfLiteTensorByteSize",
                    unsafe extern "C" fn(Handle) -> usize
                ),
                size: Size::default(),
                outputs: [0; 4],
                _profile: Profile::default(),
                _tflite: tflite,
                _edgetpu: edgetpu,
            };
            let mut key = c"device".as_ptr();
            let mut value = device_arg.as_ptr();
            native.delegate = if device.is_empty() {
                create_delegate(ptr::null_mut(), ptr::null_mut(), 0, None)
            } else {
                create_delegate(&mut key, &mut value, 1, None)
            };
            ensure!(
                !native.delegate.is_null(),
                "cannot open Coral device {device}; check device access and udev rules"
            );
            native.model = model_from_file(model_path.as_ptr());
            ensure!(!native.model.is_null(), "cannot open Coral face model");
            native.options = create_options();
            ensure!(
                !native.options.is_null(),
                "cannot create TensorFlow Lite options"
            );
            add_delegate(native.options, native.delegate);
            native.interpreter = create(native.model, native.options);
            ensure!(
                !native.interpreter.is_null() && allocate(native.interpreter) == 0,
                "cannot initialize Coral interpreter"
            );
            ensure!(
                input_count(native.interpreter) == 1 && output_count(native.interpreter) == 4,
                "unexpected Coral tensor count"
            );
            let input = (native.input)(native.interpreter, 0);
            ensure!(
                !input.is_null() && ndim(input) == 4 && datatype(input) == 3 && dim(input, 3) == 3,
                "unexpected Coral input format"
            );
            native.size = Size::new(dim(input, 2), dim(input, 1));
            ensure!(
                (1..=2048).contains(&native.size.width) && (1..=2048).contains(&native.size.height),
                "invalid Coral image size"
            );
            let mut outputs = Vec::new();
            for index in 0..4 {
                let tensor = (native.output)(native.interpreter, index);
                ensure!(
                    !tensor.is_null() && datatype(tensor) == 1,
                    "unexpected Coral output type"
                );
                let raw = name(tensor);
                ensure!(!raw.is_null(), "missing Coral output name");
                let suffix = CStr::from_ptr(raw)
                    .to_string_lossy()
                    .rsplit(':')
                    .next()
                    .and_then(|part| part.parse::<u32>().ok())
                    .unwrap_or_default();
                outputs.push((suffix, index));
            }
            outputs.sort_unstable();
            native.outputs = [outputs[0].1, outputs[1].1, outputs[2].1, outputs[3].1];
            let boxes = (native.output)(native.interpreter, native.outputs[0]);
            let count = (native.output)(native.interpreter, native.outputs[3]);
            ensure!(
                ndim(boxes) == 3 && dim(boxes, 2) == 4 && (native.byte_size)(count) == 4,
                "unexpected Coral output layout"
            );
            opencv::opencv_branch_4! {
                native._profile = profile_path(models)
                    .and_then(|path| CascadeClassifier::new(path).ok())
                    .filter(|model| !model.empty().unwrap_or(true));
            }
            Ok(native)
        }
    }

    fn output_f32(&self, index: usize) -> Result<Vec<f32>> {
        // The interpreter retains ownership; only the checked buffer is copied to Rust.
        unsafe {
            let tensor = (self.output)(self.interpreter, self.outputs[index]);
            ensure!(!tensor.is_null(), "missing Coral output tensor");
            let bytes = (self.byte_size)(tensor);
            ensure!(
                bytes != 0 && bytes.is_multiple_of(size_of::<f32>()) && bytes <= 1024 * 1024,
                "invalid Coral output size"
            );
            let mut out: Vec<f32> = vec![0.0; bytes / size_of::<f32>()];
            ensure!(
                (self.copy_output)(tensor, out.as_mut_ptr().cast(), bytes) == 0,
                "cannot read Coral output"
            );
            Ok(out)
        }
    }

    opencv::opencv_branch_4! {
    fn add_profiles(&mut self, frame: &Mat, found: &mut Vec<Detection>) -> Result<()> {
        let Some(profile) = &mut self._profile else { return Ok(()); };
        let scale = (640.0 / frame.cols().max(frame.rows()) as f32).min(1.0);
        let size = Size::new(((frame.cols() as f32 * scale).round() as i32).max(1),
            ((frame.rows() as f32 * scale).round() as i32).max(1));
        let mut small = Mat::default();
        let mut gray = Mat::default();
        let mut equalized = Mat::default();
        imgproc::resize(frame, &mut small, size, 0.0, 0.0, imgproc::INTER_AREA)?;
        imgproc::cvt_color_def(&small, &mut gray, imgproc::COLOR_BGR2GRAY)?;
        imgproc::equalize_hist(&gray, &mut equalized)?;
        let mut mirror = Mat::default();
        core::flip(&equalized, &mut mirror, 1)?;
        let minimum = (34.0 * scale).round().max(20.0) as i32;
        for (frame, flipped) in [(&equalized, false), (&mirror, true)] {
            let mut boxes: Vector<Rect> = Vector::new();
            profile.detect_multi_scale(frame, &mut boxes, 1.12, 4, 0, Size::new(minimum, minimum), Size::default())?;
            for rect in boxes {
                let x = if flipped { size.width - rect.x - rect.width } else { rect.x };
                let bounds = Box2::new(x as f32 / scale, rect.y as f32 / scale,
                    (x + rect.width) as f32 / scale, (rect.y + rect.height) as f32 / scale);
                if found.iter().all(|other| other.bounds.iou(bounds) <= 0.30) {
                    found.push(Detection { bounds, confidence: None, weak: false });
                }
            }
        }
        Ok(())
    }
    }
}

impl Detector for Coral {
    fn name(&self) -> &'static str {
        "coral"
    }
    fn device(&self) -> &str {
        &self.device
    }
    fn detect(&mut self, frame: &Mat) -> Result<Vec<Detection>> {
        let size = frame.size()?;
        let mut found: Vec<Detection> = Vec::new();
        let mut cut = Vec::new();
        for tile in detectors::tiles(size) {
            let crop = Mat::roi(frame, tile)?;
            let mut resized = Mat::default();
            let mut rgb = Mat::default();
            imgproc::resize(
                &crop,
                &mut resized,
                self.size,
                0.0,
                0.0,
                imgproc::INTER_AREA,
            )?;
            imgproc::cvt_color_def(&resized, &mut rgb, imgproc::COLOR_BGR2RGB)?;
            let bytes = rgb.data_bytes()?;
            unsafe {
                let input = (self.input)(self.interpreter, 0);
                ensure!(
                    !input.is_null()
                        && (self.copy_input)(input, bytes.as_ptr().cast(), bytes.len()) == 0,
                    "cannot copy Coral frame input"
                );
                ensure!(
                    (self.invoke)(self.interpreter) == 0,
                    "Coral inference failed"
                );
            }
            let boxes = self.output_f32(0)?;
            let scores = self.output_f32(2)?;
            let count = self.output_f32(3)?[0] as usize;
            ensure!(
                count <= boxes.len() / 4 && count <= scores.len(),
                "invalid Coral detection count"
            );
            for (coordinates, score) in boxes.as_chunks::<4>().0.iter().zip(scores).take(count) {
                if !score.is_finite() || score < 0.35 {
                    continue;
                }
                let x = |v: f32| v.clamp(0.0, 1.0) * tile.width as f32 + tile.x as f32;
                let y = |v: f32| v.clamp(0.0, 1.0) * tile.height as f32 + tile.y as f32;
                let bounds = Box2::new(
                    x(coordinates[1]),
                    y(coordinates[0]),
                    x(coordinates[3]),
                    y(coordinates[2]),
                );
                cut.push(detectors::is_cut(bounds, tile, size));
                found.push(Detection {
                    bounds,
                    confidence: Some(score),
                    weak: false,
                });
            }
        }
        opencv::opencv_branch_4! { self.add_profiles(frame, &mut found)?; }
        // The profiles come from the whole picture.
        cut.resize(found.len(), false);
        Ok(merge(found.into_iter().zip(cut).collect()))
    }
}

impl Drop for Coral {
    fn drop(&mut self) {
        // Destroy the interpreter before the delegate, model, and shared libraries.
        unsafe {
            for (handle, delete) in [
                (self.interpreter, self.delete_interpreter),
                (self.options, self.delete_options),
                (self.model, self.delete_model),
                (self.delegate, self.delete_delegate),
            ] {
                if !handle.is_null() {
                    delete(handle);
                }
            }
        }
    }
}
