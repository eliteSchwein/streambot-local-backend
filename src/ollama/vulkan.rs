//! The Vulkan extension of the managed Ollama (TS OllamaHelper): detects GPUs that can use it and installs
//! the drivers (on arm64 also a self-built backend) in the background.
use super::{emit_update, is_enabled, is_external, is_installed, restart, set_vulkan_progress, state, tools, config, Layout};
use crate::{internal::{log, runtime}, update::{self, progress::scale_percent, runner::{run_streaming, LineCallback}}};
use serde_json::{json, Value};
use std::{path::Path, sync::{atomic::{AtomicBool, Ordering::SeqCst}, Arc}};

/// Kernel DRM drivers that have a Vulkan driver (Mesa or the vendor's).
const CAPABLE_DRIVERS: [&str; 11] = ["i915", "xe", "amdgpu", "nvidia", "nouveau", "v3d", "msm", "panfrost", "panthor", "asahi", "virtio_gpu"];

static INSTALLING: AtomicBool = AtomicBool::new(false);

fn has_backend(layout: &Layout) -> bool { layout.root().join("lib/ollama/vulkan/libggml-vulkan.so").exists() }
fn extension_enabled(layout: &Layout) -> bool { layout.root().join(".vulkan-extension").exists() }

/// Kernel drivers of the GPU render nodes.
pub fn gpu_drivers(drm: &Path) -> Vec<String> {
    let mut drivers: Vec<String> = Vec::new();
    let Ok(entries) = std::fs::read_dir(drm) else { return drivers };
    let mut names: Vec<String> = entries.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).filter(|name| name.starts_with("renderD")).collect();
    names.sort();
    for name in names {
        let Some(driver) = std::fs::canonicalize(drm.join(&name).join("device/driver")).ok().and_then(|path| path.file_name().map(|name| name.to_string_lossy().into_owned())) else { continue };
        if !drivers.contains(&driver) { drivers.push(driver); }
    }
    drivers
}

fn has_runtime() -> bool {
    let loader = ["/usr/lib", "/usr/lib64", "/usr/lib/x86_64-linux-gnu", "/usr/lib/aarch64-linux-gnu", "/usr/local/lib"].iter().any(|dir| Path::new(dir).join("libvulkan.so.1").exists());
    let icd = ["/usr/share/vulkan/icd.d", "/etc/vulkan/icd.d"].iter().any(|dir| std::fs::read_dir(dir).is_ok_and(|entries| entries.flatten().any(|entry| entry.file_name().to_string_lossy().ends_with(".json"))));
    loader && icd
}

/// Device names of `vulkaninfo --summary`, without software rasterizers (llvmpipe is a CPU).
pub fn parse_devices(output: &str) -> Vec<String> {
    let mut devices = Vec::new();
    let mut device_type = String::new();
    for line in output.lines() {
        if let Some(kind) = line.split_once("deviceType").and_then(|(_, rest)| rest.trim_start().strip_prefix('=')).map(|rest| rest.trim().split_whitespace().next().unwrap_or_default().to_owned()) { device_type = kind; continue; }
        if let Some(name) = line.split_once("deviceName").and_then(|(_, rest)| rest.trim_start().strip_prefix('=')) {
            if !device_type.to_uppercase().contains("CPU") { devices.push(name.trim().to_owned()); }
        }
    }
    devices
}

async fn devices() -> Vec<String> { tools::run("vulkaninfo", &["--summary"]).await.map(|output| parse_devices(&output)).unwrap_or_default() }

pub fn status_of(capable: bool, runtime: bool, backend: bool) -> &'static str { if runtime && backend { "installed" } else if capable { "installable" } else { "unsupported" } }

pub async fn refresh_status() -> Value {
    let layout = Layout::real();
    let drivers = gpu_drivers(Path::new("/sys/class/drm"));
    let capable = drivers.iter().any(|driver| CAPABLE_DRIVERS.contains(&driver.as_str()));
    let runtime = has_runtime();
    let backend = is_installed() && has_backend(&layout);
    let found = if runtime { devices().await } else { Vec::new() };
    let status = json!({"status": status_of(capable, runtime, backend), "gpu_drivers": drivers, "runtime": runtime, "backend": backend, "devices": found});
    state().vulkan = Some(status.clone());
    emit_update();
    status
}

/// The install script's phases and ninja's `[n/total]` lines become progress.
fn handle_line(line: &str, stderr: bool) {
    let building = state().vulkan_install.as_ref().is_some_and(|current| current["stage"] == "building");
    if building {
        if let Some((done, total, message)) = ninja_step(line) {
            set_vulkan_progress(Some(json!({"stage": "building", "percent": scale_percent(done / total * 100.0, 10.0, 99.0), "completed": done, "total": total, "unit": "steps", "message": message})));
            return;
        }
    }
    let lower = line.to_lowercase();
    let phase = [("installing vulkan drivers", "dependencies", 0), ("missing build dependencies", "dependencies", 1), ("installing build dependencies", "dependencies", 1), ("configuring vulkan backend", "configuring", 5), ("building vulkan backend", "building", 10)]
        .iter().find(|(prefix, _, _)| lower.starts_with(prefix)).copied()
        .or_else(|| (lower.starts_with("downloading ollama") && lower.contains("source")).then_some(("", "downloading", 2)));
    if let Some((_, stage, percent)) = phase { set_vulkan_progress(Some(json!({"stage": stage, "percent": percent, "message": line}))); }
    super::log_child_output("ollama vulkan", line, stderr);
}

/// `[123/456] Building CXX object ...`
pub fn ninja_step(line: &str) -> Option<(f64, f64, String)> {
    let rest = line.strip_prefix('[')?;
    let (counts, message) = rest.split_once(']')?;
    let (done, total) = counts.split_once('/')?;
    Some((done.parse().ok()?, total.parse().ok()?, message.trim().to_owned()))
}

async fn run_install(force: bool) {
    if INSTALLING.swap(true, SeqCst) { return; }
    set_vulkan_progress(Some(json!({"stage": "preparing"})));
    let result = async {
        let script = update::install_script("install_ollama_vulkan.sh")?;
        let script = script.to_string_lossy().into_owned();
        let args: Vec<&str> = if force { vec![script.as_str(), "--force"] } else { vec![script.as_str()] };
        let root = Layout::real().root().to_string_lossy().into_owned();
        let on_line: LineCallback = Arc::new(handle_line);
        run_streaming("bash", &args, None, &[("OLLAMA_ROOT", &root)], on_line).await?;
        refresh_status().await;
        if !has_backend(&Layout::real()) { return Err("vulkan backend was not installed, see the log for details".to_owned()); }
        log::success("ollama vulkan extension is installed");
        let section = config::get().await;
        if is_enabled(&section) && !is_external(&section) && Layout::real().is_service_installed() { let _ = restart().await; }
        Ok(())
    }.await;
    if let Err(message) = result {
        let first = message.lines().next().unwrap_or_default().to_owned();
        let message = format!("vulkan extension install failed: {first}");
        state().error = message.clone();
        log::warn(&message);
    }
    INSTALLING.store(false, SeqCst);
    set_vulkan_progress(None);
}

/// Installs the Vulkan extension in the background; the progress is part of the panel update.
pub async fn install_extension() -> Result<Value, String> {
    let section = config::get().await;
    if !is_enabled(&section) || is_external(&section) { return Err("the vulkan extension is only available for the internal ollama".into()); }
    if !is_installed() { return Err("ollama is not installed yet".into()); }
    if refresh_status().await["status"] == "unsupported" { return Err("no GPU with vulkan support was found".into()); }
    state().error.clear();
    runtime::spawn(run_install(true));
    Ok(super::update().await)
}

/// On start: rebuilds a self-built backend that no longer matches a new Ollama, and refreshes the status.
pub fn ensure_backend() {
    if std::env::var("OLLAMA_VULKAN").is_ok_and(|value| value == "0") { return; }
    let layout = Layout::real();
    if !has_backend(&layout) && extension_enabled(&layout) && !INSTALLING.load(SeqCst) {
        log::notice("rebuilding the ollama vulkan extension for the new ollama version");
        runtime::spawn(run_install(false));
    }
    runtime::spawn(async { refresh_status().await; });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vulkaninfo_devices_skip_software_rasterizers() {
        let output = "Devices:\n========\nGPU0:\n\tdeviceType         = PHYSICAL_DEVICE_TYPE_DISCRETE_GPU\n\tdeviceName         = NVIDIA GeForce RTX 4090\nGPU1:\n\tdeviceType         = PHYSICAL_DEVICE_TYPE_INTEGRATED_GPU\n\tdeviceName         = Intel(R) Graphics\nGPU2:\n\tdeviceType         = PHYSICAL_DEVICE_TYPE_CPU\n\tdeviceName         = llvmpipe (LLVM 19)\n";
        assert_eq!(parse_devices(output), ["NVIDIA GeForce RTX 4090", "Intel(R) Graphics"]);
    }

    #[test]
    fn the_status_follows_runtime_backend_and_gpu() {
        assert_eq!((status_of(true, true, true), status_of(true, false, true), status_of(false, true, false), status_of(false, false, false)), ("installed", "installable", "unsupported", "unsupported"));
    }

    #[test]
    fn ninja_lines_give_the_step() {
        assert_eq!(ninja_step("[12/480] Building CXX object ggml.o"), Some((12.0, 480.0, "Building CXX object ggml.o".into())));
        assert_eq!(ninja_step("Building CXX"), None);
        assert_eq!(ninja_step("[x/3] a"), None);
    }

    #[test]
    fn drivers_come_from_the_render_nodes() {
        let dir = std::env::temp_dir().join(format!("streambot-drm-{}", uuid::Uuid::new_v4()));
        let driver = dir.join("drivers/nvidia");
        std::fs::create_dir_all(&driver).unwrap();
        for node in ["renderD128", "renderD129"] {
            std::fs::create_dir_all(dir.join(node).join("device")).unwrap();
            std::os::unix::fs::symlink(&driver, dir.join(node).join("device/driver")).unwrap();
        }
        std::fs::create_dir_all(dir.join("card0")).unwrap();
        assert_eq!(gpu_drivers(&dir), ["nvidia"]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
