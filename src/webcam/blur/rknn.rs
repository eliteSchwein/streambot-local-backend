//! Native Rockchip RKNN Runtime bindings for the YuNet model.
use anyhow::{Context, Result, ensure};
use libloading::Library;
use std::{ffi::c_void, path::Path, ptr, slice};

#[repr(C)]
struct Input {
    index: u32,
    data: *mut c_void,
    size: u32,
    pass_through: u8,
    datatype: i32,
    format: i32,
}

#[derive(Clone, Copy)]
#[repr(C)]
struct Output {
    want_float: u8,
    preallocated: u8,
    index: u32,
    data: *mut c_void,
    size: u32,
}

type ContextId = u64;
type Init = unsafe extern "C" fn(*mut ContextId, *mut c_void, u32, u32, *mut c_void) -> i32;
type Query = unsafe extern "C" fn(ContextId, i32, *mut c_void, u32) -> i32;
type SetInputs = unsafe extern "C" fn(ContextId, u32, *mut Input) -> i32;
type Run = unsafe extern "C" fn(ContextId, *mut c_void) -> i32;
type GetOutputs = unsafe extern "C" fn(ContextId, u32, *mut Output, *mut c_void) -> i32;
type ReleaseOutputs = unsafe extern "C" fn(ContextId, u32, *mut Output) -> i32;
type Destroy = unsafe extern "C" fn(ContextId) -> i32;

pub(super) struct Rknn {
    context: ContextId,
    set_inputs: SetInputs,
    run: Run,
    get_outputs: GetOutputs,
    release_outputs: ReleaseOutputs,
    destroy: Destroy,
    outputs: u32,
    _library: Library,
}

fn check(code: i32) -> Result<()> {
    ensure!(code == 0, "RKNN runtime error {code}");
    Ok(())
}

impl Rknn {
    pub fn load(model: &Path) -> Result<Self> {
        ensure!(
            cfg!(target_arch = "aarch64"),
            "RKNN requires an ARM64 Rockchip host"
        );
        let mut bytes =
            std::fs::read(model).with_context(|| format!("load {}", model.display()))?;
        ensure!(!bytes.is_empty(), "empty RKNN model");
        // The symbols and repr(C) layouts match Rockchip's rknn_api.h.
        unsafe {
            let library = Library::new("librknnrt.so")?;
            let init = *library.get::<Init>(b"rknn_init")?;
            let query = *library.get::<Query>(b"rknn_query")?;
            let mut runtime = Self {
                context: 0,
                set_inputs: *library.get(b"rknn_inputs_set")?,
                run: *library.get(b"rknn_run")?,
                get_outputs: *library.get(b"rknn_outputs_get")?,
                release_outputs: *library.get(b"rknn_outputs_release")?,
                destroy: *library.get(b"rknn_destroy")?,
                outputs: 0,
                _library: library,
            };
            let mut context = 0;
            check(init(
                &mut context,
                bytes.as_mut_ptr().cast(),
                u32::try_from(bytes.len())?,
                0,
                ptr::null_mut(),
            ))?;
            runtime.context = context;
            let mut counts = [0u32; 2];
            check(query(
                context,
                0,
                counts.as_mut_ptr().cast(),
                size_of_val(&counts) as u32,
            ))?;
            ensure!(
                counts[0] == 1 && (9..=12).contains(&counts[1]),
                "unexpected RKNN YuNet tensor count"
            );
            runtime.outputs = counts[1];
            Ok(runtime)
        }
    }

    pub fn infer(&self, image: &mut [u8]) -> Result<Vec<Vec<f32>>> {
        let mut input = Input {
            index: 0,
            data: image.as_mut_ptr().cast(),
            size: image.len().try_into()?,
            pass_through: 0,
            datatype: 3,
            format: 1, // UINT8, NHWC
        };
        let mut outputs: Vec<_> = (0..self.outputs)
            .map(|index| Output {
                want_float: 1,
                preallocated: 0,
                index,
                data: ptr::null_mut(),
                size: 0,
            })
            .collect();

        // Copy outputs before giving ownership back to the runtime.
        unsafe {
            check((self.set_inputs)(self.context, 1, &mut input))?;
            check((self.run)(self.context, ptr::null_mut()))?;
            check((self.get_outputs)(
                self.context,
                self.outputs,
                outputs.as_mut_ptr(),
                ptr::null_mut(),
            ))?;
            let copied: Result<Vec<Vec<f32>>> = outputs
                .iter()
                .map(|output| {
                    let length = output.size as usize / size_of::<f32>();
                    ensure!(
                        !output.data.is_null()
                            && output.data.cast::<f32>().is_aligned()
                            && length != 0
                            && length <= 640 * 640 * 12
                            && (output.size as usize).is_multiple_of(size_of::<f32>()),
                        "invalid RKNN output"
                    );
                    Ok(slice::from_raw_parts(output.data.cast::<f32>(), length).to_vec())
                })
                .collect();
            let released = check((self.release_outputs)(
                self.context,
                self.outputs,
                outputs.as_mut_ptr(),
            ));
            let copied = copied?;
            released?;
            Ok(copied)
        }
    }
}

impl Drop for Rknn {
    fn drop(&mut self) {
        if self.context != 0 {
            // The context belongs to this instance and the driver is still loaded.
            unsafe {
                (self.destroy)(self.context);
            }
        }
    }
}
