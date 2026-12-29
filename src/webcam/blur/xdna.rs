//! AMD XDNA NPUs through the Vitis AI provider of AMD's own ONNX Runtime build.
use super::{detectors, tracking::Kind};
use anyhow::{Context, Result, ensure};
use ort::{
    environment::Environment,
    ep::{self, ArbitrarilyConfigurableExecutionProvider, ExecutionProvider},
    session::Session,
    value::Tensor,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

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

/// File name of AMD's own report about the operator assignment (`XLNX_ONNX_EP_REPORT_FILE`).
pub(in crate::webcam) const REPORT_FILE: &str = "vitisai_ep_report.json";

/// A model for the NPU and how many convolutions it has.
pub(super) struct Model {
    pub(super) file: &'static str,
    pub(super) convolutions: usize,
}

/// Where the nodes of a test run were executed.
#[derive(Debug, Default, PartialEq)]
struct Placement {
    /// `provider: operator count, ...`
    summary: String,
    /// Convolutions that ran as single nodes. The NPU gets them compiled into larger nodes, so these are on the CPU,
    /// even if the provider lists them as its own: it also has CPU kernels.
    single_convolutions: usize,
}

fn placement(profile: &Value) -> Placement {
    let mut counts: BTreeMap<&str, BTreeMap<&str, usize>> = BTreeMap::new();
    for args in profile
        .as_array()
        .into_iter()
        .flatten()
        .map(|event| &event["args"])
    {
        if let (Some(provider), Some(operator)) =
            (args["provider"].as_str(), args["op_name"].as_str())
        {
            *counts
                .entry(provider)
                .or_default()
                .entry(operator)
                .or_default() += 1;
        }
    }
    let single_convolutions = counts
        .values()
        .flatten()
        .filter(|(operator, _)| matches!(**operator, "Conv" | "FusedConv" | "QLinearConv"))
        .map(|(_, count)| count)
        .sum();
    let summary = counts
        .iter()
        .map(|(provider, operators)| {
            let operators: Vec<String> = operators
                .iter()
                .map(|(operator, count)| format!("{operator} {count}"))
                .collect();
            format!("{provider}: {}", operators.join(", "))
        })
        .collect::<Vec<_>>()
        .join("; ");
    Placement {
        summary,
        single_convolutions,
    }
}

/// Nodes on the NPU according to AMD's report.
fn reported_npu_nodes(report: &Value) -> Option<u64> {
    let devices = report["deviceStat"].as_array()?;
    Some(
        devices
            .iter()
            .filter(|device| device["name"] == "NPU")
            .filter_map(|device| device["nodeNum"].as_u64())
            .sum(),
    )
}

/// How long two models run at the same time in a test.
const TOGETHER: Duration = Duration::from_secs(10);

/// The preset in AMD's `vaip_config.json`. These two compile for XDNA1, the documented X1 leaves everything to the CPU
/// there. On a Ryzen 5 7640U faces take 34 ms with the first one and 46 ms with the other, plates 52 ms and 35 ms.
fn target(generation: Generation, kind: Kind) -> &'static str {
    match (generation, kind) {
        (Generation::Xdna1, Kind::Face) => "RyzenAI_vision_config_2",
        (Generation::Xdna1, Kind::Plate) => "X1-Benchmark",
        (Generation::Xdna2, _) => "X2",
    }
}

/// The options of the generation; the caller adds the cache.
fn provider(root: &Path, generation: Generation, kind: Kind) -> Result<ep::Vitis> {
    let provider = ep::Vitis::default();
    if generation == Generation::Xdna2 {
        return Ok(provider);
    }
    let xclbin = root.join("xdna/phoenix-4x4.xclbin");
    ensure!(xclbin.is_file(), "{} is missing", xclbin.display());
    // The options after the target switch off what only XDNA2 can do.
    Ok([
        ("target", target(generation, kind)),
        ("enable_txn_elf", "0"),
        ("is_preemptible", "0"),
        ("dd_use_elf_flow", "0"),
        ("enable_preemption", "0"),
    ]
    .into_iter()
    .fold(
        provider.with_xclbin(xclbin.display()),
        |provider, (name, value)| provider.with_arbitrary_config(name, value),
    ))
}

/// Compiles the model into `cache/key` and runs it once. The provider silently leaves models it cannot run to the CPU,
/// so only this run proves where the work is done.
fn compile(
    environment: &Environment,
    path: &Path,
    provider: ep::Vitis,
    cache: &Path,
    key: &str,
) -> Result<(Session, Placement, Option<u64>)> {
    ensure!(
        ep::Vitis::is_available().unwrap_or(false),
        "the loaded ONNX Runtime has no Vitis AI provider"
    );
    let provider = provider
        .with_cache_dir(cache.display())
        .with_cache_key(key)
        .with_cache_in_memory(false);
    let profile = cache.join(format!("profile-{}", uuid::Uuid::new_v4()));
    let mut session = Session::builder(environment)?
        .with_execution_providers([provider.build().error_on_failure()])
        .map_err(|error| anyhow::anyhow!("{error}"))?
        .with_profiling(&profile)
        .map_err(|error| anyhow::anyhow!("{error}"))?
        .commit_from_file(path)?;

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
    let placement = placement(&serde_json::from_slice(&events?)?);
    // Optional: not every version writes it.
    let reported = std::fs::read(cache.join(key).join(REPORT_FILE))
        .ok()
        .and_then(|report| reported_npu_nodes(&serde_json::from_slice(&report).ok()?));
    Ok((session, placement, reported))
}

pub(super) fn session(
    environment: &Environment,
    model: &Model,
    root: &Path,
    generation: Generation,
    kind: Kind,
) -> Result<Session> {
    let path = crate::update::bundled("meta/webcam", model.file)
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let cache = root.join("xdna/cache").join(generation.label());
    // The hash tells a changed model apart after an update, the target a result compiled with other options.
    let hash: String = Sha256::digest(std::fs::read(&path)?)
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let key = format!("{}-{hash}-{}", model.file, target(generation, kind));
    std::fs::create_dir_all(&cache)?;
    // The first start compiles the model into the cache: one worker at a time, the others reuse the result.
    let lock = std::fs::File::create(cache.join(".lock"))?;
    lock.lock()?;

    let provider = provider(root, generation, kind)?;
    let (session, placement, reported) = compile(environment, &path, provider, &cache, &key)?;
    eprintln!(
        "blur worker: {} test run of {}: {} of {} convolutions on the CPU, AMD reports {} NPU nodes [{}]",
        generation.label(),
        model.file,
        placement.single_convolutions,
        model.convolutions,
        reported.map_or("no".to_owned(), |nodes| nodes.to_string()),
        placement.summary
    );
    ensure!(
        placement.single_convolutions * 2 < model.convolutions && reported != Some(0),
        "the NPU does not run {} ({} of {} convolutions are on the CPU)",
        model.file,
        placement.single_convolutions,
        model.convolutions
    );
    Ok(session)
}

/// One attempt of `scripts/test_xdna.sh`: `xdna1|xdna2 <model> <empty cache folder> [provider option=value ...]`.
/// Prints everything the runtime logs, the placement (`RESULT`) and the comparison with the
/// CPU (`CHECK`). With `with=<second model>` both detect at the same time instead, on
/// the NPU, then with the first one on the CPU.
pub(in crate::webcam) fn test(root: &Path, args: &[String]) -> Result<()> {
    let [generation, model, cache, options @ ..] = args else {
        anyhow::bail!("usage: xdna1|xdna2 <model> <cache folder> [option=value ...]");
    };
    let generation = Generation::parse(generation).context("unknown NPU generation")?;
    let kind = |model: &str| {
        let is_plate = Path::new(model)
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("plate"));
        if is_plate { Kind::Plate } else { Kind::Face }
    };
    let mut first = provider(root, generation, kind(model))?;
    let mut second_model = None;
    for option in options {
        let (name, value) = option
            .split_once('=')
            .with_context(|| format!("{option} is not option=value"))?;
        match name {
            "with" => second_model = Some(value),
            _ => first = first.with_arbitrary_config(name, value),
        }
    }
    if let Some(warning) = raise_memlock() {
        eprintln!("{warning}");
    }
    let library = runtime_library(root).context("AMD's ONNX Runtime is not installed")?;
    let environment = ort::init_from(&library)?
        .with_logger(std::sync::Arc::new(|level, category, _, _, message| {
            eprintln!("[{level:?}] {category}: {message}")
        }))
        .build()?;
    let load = |model: &str, provider, key| -> Result<Session> {
        let (session, placement, reported) = compile(
            &environment,
            Path::new(model),
            provider,
            Path::new(cache),
            key,
        )?;
        println!(
            "RESULT {} convolutions on the CPU, AMD reports {} NPU nodes [{}]",
            placement.single_convolutions,
            reported.map_or("no".to_owned(), |nodes| nodes.to_string()),
            placement.summary
        );
        Ok(session)
    };
    let session = load(model, first, "model")?;
    let cpu = detectors::session_builder(&environment)?.commit_from_file(model)?;
    let Some(second_model) = second_model else {
        println!("CHECK {}", detectors::compare(kind(model), session, cpu)?);
        return Ok(());
    };
    let second = provider(root, generation, kind(second_model))?;
    let second_session = load(second_model, second.clone(), "second")?;
    let together = |first, first_name, second| {
        let filters = vec![
            (kind(model), first, first_name),
            (kind(second_model), second, "NPU"),
        ];
        detectors::run_together(filters, TOGETHER)
    };
    println!("CHECK both {}", together(session, "NPU", second_session)?);
    let second_session = load(second_model, second, "second")?;
    println!("CHECK split {}", together(cpu, "CPU", second_session)?);
    Ok(())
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
    fn a_profile_shows_where_the_convolutions_ran() {
        let node = |provider: &str, operator: &str| json!({"cat": "Node", "args": {"provider": provider, "op_name": operator}});
        let session = json!({"cat": "Session", "args": {}});
        let (npu, cpu) = ("VitisAIExecutionProvider", "CPUExecutionProvider");
        // The provider took nodes, but only for its CPU kernels.
        let helpers = json!([
            session,
            node(npu, "QuantizeLinear"),
            node(npu, "Conv"),
            node(cpu, "FusedConv")
        ]);
        assert_eq!(
            placement(&helpers),
            Placement {
                summary: "CPUExecutionProvider: FusedConv 1; VitisAIExecutionProvider: Conv 1, QuantizeLinear 1".into(),
                single_convolutions: 2
            }
        );
        let compiled = json!([node(npu, "compiled_0"), node(cpu, "Transpose")]);
        assert_eq!(placement(&compiled).single_convolutions, 0);
        assert_eq!(placement(&json!({})), Placement::default());
    }

    #[test]
    fn amds_report_names_the_npu_nodes() {
        let report = json!({"deviceStat": [{"name": "all", "nodeNum": 400}, {"name": "CPU", "nodeNum": 2}, {"name": "NPU", "nodeNum": 398}]});
        assert_eq!(reported_npu_nodes(&report), Some(398));
        assert_eq!(
            reported_npu_nodes(&json!({"deviceStat": [{"name": "CPU", "nodeNum": 2}]})),
            Some(0)
        );
        assert_eq!(reported_npu_nodes(&json!({})), None);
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
