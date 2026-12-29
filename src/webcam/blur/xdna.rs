//! AMD XDNA NPUs through the Vitis AI provider of AMD's own ONNX Runtime build.
use anyhow::{Context, Result, ensure};
use ort::{
    environment::Environment,
    ep::{self, ExecutionProvider},
    session::Session,
    value::Tensor,
};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Locked memory the driver needs for its buffers; the usual default of 8 MiB is not enough.
const WANTED_MEMLOCK: libc::rlim_t = 512 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Generation {
    Xdna1,
    Xdna2,
}

impl Generation {
    /// The accelerator names `assign_accelerators` hands to the worker.
    pub(super) fn parse(accelerator: &str) -> Option<Self> {
        match accelerator {
            "xdna1" => Some(Self::Xdna1),
            "xdna2" => Some(Self::Xdna2),
            _ => None,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Xdna1 => "XDNA1",
            Self::Xdna2 => "XDNA2",
        }
    }
}

/// Any XDNA request, also one without a usable NPU ("xdna").
pub(super) fn is_requested(accelerator: &str) -> bool {
    accelerator.starts_with("xdna")
}

pub(super) fn python_dir(root: &Path) -> PathBuf {
    root.join("xdna/python")
}

/// AMD's ONNX Runtime; the wheel only ships the versioned file name.
pub(super) fn runtime_library(root: &Path) -> Option<PathBuf> {
    std::fs::read_dir(python_dir(root).join("onnxruntime/capi"))
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("libonnxruntime.so"))
        })
}

/// Raises the soft memlock limit as far as allowed. Returns a hint when that is probably too little.
pub(super) fn raise_memlock() -> Option<String> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid rlimit for the duration of both calls.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_MEMLOCK, &mut limit) != 0 {
            return None;
        }
        if limit.rlim_cur < limit.rlim_max {
            limit.rlim_cur = limit.rlim_max;
            libc::setrlimit(libc::RLIMIT_MEMLOCK, &limit);
        }
    }
    (limit.rlim_max < WANTED_MEMLOCK).then(|| {
        format!(
            "xdna: the locked memory limit is only {} MiB, the NPU may fail (set LimitMEMLOCK=infinity for the service)",
            limit.rlim_max >> 20
        )
    })
}

/// Nodes the provider took and all executed nodes, from an ONNX Runtime profile.
fn offloaded_nodes(profile: &Value) -> (usize, usize) {
    let providers: Vec<&str> = profile
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|event| event["args"]["provider"].as_str())
        .collect();
    let offloaded = providers
        .iter()
        .filter(|provider| **provider == "VitisAIExecutionProvider")
        .count();
    (offloaded, providers.len())
}

pub(super) fn session(
    environment: &Environment,
    model: &Path,
    root: &Path,
    generation: Generation,
) -> Result<Session> {
    ensure!(
        ep::Vitis::is_available().unwrap_or(false),
        "the loaded ONNX Runtime has no Vitis AI provider"
    );
    ensure!(
        model.is_file(),
        "{} is missing, install the webcam blur again",
        model.display()
    );
    let cache = root.join("xdna/cache").join(generation.label());
    std::fs::create_dir_all(&cache)?;
    // The first start compiles the model into the cache: one worker at a time, the others reuse the result.
    let lock = std::fs::File::create(cache.join(".lock"))?;
    lock.lock()?;

    let mut provider = ep::Vitis::default()
        .with_cache_dir(cache.display())
        .with_cache_in_memory(false);
    if generation == Generation::Xdna1 {
        let xclbin = root.join("xdna/phoenix-4x4.xclbin");
        ensure!(xclbin.is_file(), "{} is missing", xclbin.display());
        provider = provider
            .with_target(ep::vitis::Target::X1)
            .with_xclbin(xclbin.display());
    }
    let profile = cache.join(format!("profile-{}", uuid::Uuid::new_v4()));
    let mut session = Session::builder(environment)?
        .with_execution_providers([provider.build().error_on_failure()])
        .map_err(|error| anyhow::anyhow!("{error}"))?
        .with_profiling(&profile)
        .map_err(|error| anyhow::anyhow!("{error}"))?
        .commit_from_file(model)?;

    // The provider silently leaves models it cannot run to the CPU, so one run proves where the nodes are.
    let shape = session
        .inputs()
        .first()
        .and_then(|input| input.dtype().tensor_shape())
        .context("model has no tensor input")?
        .iter()
        .map(|&extent| usize::try_from(extent))
        .collect::<Result<Vec<_>, _>>()
        .context("model input has a dynamic shape")?;
    let blank = vec![0.0_f32; shape.iter().product()];
    let run = session
        .run(ort::inputs![Tensor::from_array((shape, blank))?])
        .map(drop);
    let written = PathBuf::from(session.end_profiling()?);
    let events = std::fs::read(&written);
    // A leftover profile only wastes a little space.
    let _ = std::fs::remove_file(&written);
    run?;
    let (offloaded, total) = offloaded_nodes(&serde_json::from_slice(&events?)?);
    ensure!(
        offloaded > 0,
        "the NPU took none of the {total} nodes of {}",
        model.display()
    );
    eprintln!(
        "blur worker: {} runs {offloaded} of {total} nodes of {}",
        generation.label(),
        model.display()
    );
    Ok(session)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_detected_generation_is_usable() {
        assert_eq!(Generation::parse("xdna1"), Some(Generation::Xdna1));
        assert_eq!(Generation::parse("xdna2"), Some(Generation::Xdna2));
        assert_eq!(Generation::parse("xdna"), None);
        assert!(is_requested("xdna") && is_requested("xdna1") && !is_requested("gpu"));
    }

    #[test]
    fn a_profile_shows_whether_the_npu_took_anything() {
        let node = |provider: &str| json!({"cat": "Node", "args": {"provider": provider}});
        let session = json!({"cat": "Session", "args": {}});
        let mixed = json!([
            session,
            node("VitisAIExecutionProvider"),
            node("CPUExecutionProvider")
        ]);
        assert_eq!(offloaded_nodes(&mixed), (1, 2));
        assert_eq!(
            offloaded_nodes(&json!([session, node("CPUExecutionProvider")])),
            (0, 1)
        );
        assert_eq!(offloaded_nodes(&json!({})), (0, 0));
    }

    #[test]
    fn the_runtime_library_is_found_by_its_versioned_name() {
        let root = std::env::temp_dir().join(format!("streambot-xdna-{}", uuid::Uuid::new_v4()));
        assert_eq!(runtime_library(&root), None);
        let capi = python_dir(&root).join("onnxruntime/capi");
        std::fs::create_dir_all(&capi).unwrap();
        std::fs::write(capi.join("libonnxruntime_providers_vitisai.so"), "").unwrap();
        assert_eq!(runtime_library(&root), None);
        std::fs::write(capi.join("libonnxruntime.so.1.30.0"), "").unwrap();
        assert_eq!(
            runtime_library(&root),
            Some(capi.join("libonnxruntime.so.1.30.0"))
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
