//! The update manager (TS UpdateHelper): git checkouts, apt packages, the system's apt upgrades,
//! ollama and piper, with live progress, `notify_update_manager` and the `system/update*` APIs.
//! Everything that touches the machine (git, apt, sudo, curl, npm, systemctl) goes through `runner`.
pub mod progress;
pub mod runner;

use crate::{abstracts::api::FnApi, config::{self, value}, internal::{log, runtime}, macros::js, server::{apis::register, registry}};
use progress::{parse_git_progress, run_install_script, scale_percent, AptTracker, Progress, ProgressCallback};
use runner::{run, run_streaming, LineCallback};
use serde_json::{json, Map, Value};
use std::{collections::BTreeSet, path::{Path, PathBuf}, sync::{Arc, LazyLock, Mutex, MutexGuard}, time::{Duration, Instant}};
use tokio::task::AbortHandle;

const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(250);

/// One `[update_manager <name>]`: where it comes from and what happens after an update.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ManagerConfig {
    pub git: Option<String>,
    pub path: Option<PathBuf>,
    pub package: Option<String>,
    pub service: Option<String>,
    pub user_service: bool,
    pub reload: Option<String>,
    pub npm_install: bool,
    pub ollama: bool,
    pub piper: bool,
}

#[derive(Default)]
struct State {
    /// name -> manager state (insertion order = the order the panel shows).
    managers: Map<String, Value>,
    update_all: bool,
    initialized: bool,
    last_emit: Option<Instant>,
    emit_timer: Option<AbortHandle>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));

fn state() -> MutexGuard<'static, State> { STATE.lock().unwrap_or_else(|e| e.into_inner()) }

/// The tests never touch the real home (git checkouts, piper, ollama live below it).
#[cfg(test)]
static TEST_HOME: Mutex<Option<PathBuf>> = Mutex::new(None);

fn home() -> PathBuf {
    #[cfg(test)]
    if let Some(home) = TEST_HOME.lock().unwrap_or_else(|e| e.into_inner()).clone() { return home; }
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

// --- config ------------------------------------------------------------------------------------------------

fn boolean(value: &Value) -> bool {
    match value {
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => matches!(text.trim().to_lowercase().as_str(), "true" | "1" | "yes" | "on"),
        _ => false,
    }
}

/// TS `normalizePath`: `$HOME` and `~` expanded, then made absolute and cleaned (without touching the disk).
fn normalize_path(value: &str) -> PathBuf {
    let home = home();
    let expanded = if value == "$HOME" || value == "~" { home.clone() }
        else if let Some(rest) = value.strip_prefix("$HOME/").or_else(|| value.strip_prefix("~/")) { home.join(rest) }
        else { PathBuf::from(value) };
    let absolute = if expanded.is_absolute() { expanded } else { std::env::current_dir().unwrap_or_default().join(expanded) };
    let mut clean = PathBuf::new();
    for part in absolute.components() {
        match part {
            std::path::Component::ParentDir => { clean.pop(); }
            std::path::Component::CurDir => {}
            other => clean.push(other),
        }
    }
    clean
}

fn text(raw: &Value, key: &str) -> Option<String> {
    let value = js::to_string(raw.get(key).filter(|v| js::truthy(v))?).trim().to_owned();
    Some(value)
}

fn normalize_config(raw: &Value) -> ManagerConfig {
    ManagerConfig {
        git: text(raw, "git"), path: text(raw, "path").map(|path| normalize_path(&path)), package: text(raw, "package"), service: text(raw, "service"), reload: text(raw, "reload"),
        user_service: boolean(&raw["user_service"]), npm_install: boolean(&raw["npm_install"]), ollama: boolean(&raw["ollama"]), piper: boolean(&raw["piper"]),
    }
}

/// The built-in managers; `[update_manager <name>]` sections are merged on top.
/// The backend is delivered as an apt package like the touch panel (the TS backend was a git checkout).
fn default_managers() -> Vec<(&'static str, Value)> {
    vec![
        ("backend", json!({"package": "streambot-backend", "service": "streambotbackend"})),
        ("touch", json!({"package": "streambot-touch", "service": "streambottouch"})),
        ("overlay", json!({"git": "https://github.com/eliteSchwein/streambot-local-overlay-frontend.git", "path": "$HOME/.local/share/streambot/stream-overlord-overlay", "reload": "overlay"})),
        ("admin", json!({"git": "https://github.com/eliteSchwein/streambot-local-admin-frontend.git", "path": "$HOME/.local/share/streambot/stream-overlord-admin", "reload": "admin"})),
        ("ollama", json!({"ollama": true})),
        ("piper", json!({"piper": true})),
    ]
}

/// TS `getUpdateManagerConfig`: defaults, overridden per key by the `[update_manager <name>]` sections, then custom managers.
pub fn manager_configs() -> Vec<(String, ManagerConfig)> {
    let configured: Vec<(String, Map<String, Value>)> = config::try_get().map(|config| config.sections_with_prefix("update_manager")
        .map(|(name, values)| (name.to_owned(), values.iter().map(|(key, raw)| (key.clone(), value::parse(raw))).collect())).collect()).unwrap_or_default();
    let extra = |name: &str| configured.iter().find(|(key, _)| key == name).map(|(_, values)| values.clone()).unwrap_or_default();

    let mut result: Vec<(String, ManagerConfig)> = default_managers().into_iter().map(|(name, defaults)| {
        let mut merged = defaults.as_object().cloned().unwrap_or_default();
        merged.extend(extra(name));
        (name.to_owned(), normalize_config(&Value::Object(merged)))
    }).collect();
    for (name, values) in &configured {
        if result.iter().any(|(known, _)| known == name) { continue; }
        result.push((name.clone(), normalize_config(&Value::Object(values.clone()))));
    }
    result
}

fn manager_type(config: &ManagerConfig) -> &'static str {
    if config.ollama { "ollama" } else if config.piper { "piper" } else if config.package.is_some() { "apt" } else { "git" }
}

// --- state and notifies -----------------------------------------------------------------------------------

fn status() -> Value { Value::Object(state().managers.clone()) }

fn emit() {
    let payload = {
        let mut state = state();
        if let Some(timer) = state.emit_timer.take() { timer.abort(); }
        state.last_emit = Some(Instant::now());
        Value::Object(state.managers.clone())
    };
    registry::notify("notify_update_manager", payload);
}

/// Progress lines can arrive very fast (apt, curl): throttled, but the latest state is always sent.
fn emit_throttled() {
    {
        let mut state = state();
        let elapsed = state.last_emit.map_or(PROGRESS_EMIT_INTERVAL, |at| at.elapsed());
        if elapsed < PROGRESS_EMIT_INTERVAL {
            if state.emit_timer.is_none() {
                let wait = PROGRESS_EMIT_INTERVAL - elapsed;
                state.emit_timer = Some(runtime::spawn(async move { tokio::time::sleep(wait).await; emit(); }).abort_handle());
            }
            return;
        }
    }
    emit();
}

fn manager_state(name: &str) -> Option<Map<String, Value>> { state().managers.get(name).and_then(Value::as_object).cloned() }

fn set_manager(name: &str, value: Map<String, Value>) { state().managers.insert(name.to_owned(), Value::Object(value)); }

fn updating(name: &str) -> bool { manager_state(name).is_some_and(|manager| manager.get("updating") == Some(&json!(true))) }

fn set_progress(name: &str, progress: Progress) {
    let (stage_changed, first_message) = {
        let mut state = state();
        let Some(manager) = state.managers.get_mut(name).filter(|manager| manager["updating"] == json!(true)) else { return };
        let current = manager.get("progress");
        let stage_changed = current.and_then(|progress| progress.get("stage")).and_then(Value::as_str) != Some(progress.stage);
        let first_message = progress.message.is_some() && current.and_then(|progress| progress.get("message")).and_then(Value::as_str).is_none();
        manager["progress"] = progress.to_value();
        (stage_changed, first_message)
    };
    if stage_changed || first_message { emit(); } else { emit_throttled(); }
}

fn progress_callback(name: &str) -> ProgressCallback {
    let name = name.to_owned();
    Arc::new(move |progress| set_progress(&name, progress))
}

fn set_stage(name: &str, stage: &'static str, percent: Option<f64>, message: Option<String>) {
    set_progress(name, Progress { stage, percent, message, ..Progress::default() });
}

/// The fields of a previous state that survive a new check.
fn carried(previous: &Option<Map<String, Value>>, keys: &[&str]) -> Map<String, Value> {
    previous.as_ref().map(|previous| keys.iter().filter_map(|key| previous.get(*key).map(|value| ((*key).to_owned(), value.clone()))).collect()).unwrap_or_default()
}

// --- guards -----------------------------------------------------------------------------------------------

fn updating_names(exclude: Option<&str>) -> Vec<String> {
    state().managers.values().filter(|manager| manager["updating"] == json!(true) && Some(manager["name"].as_str().unwrap_or_default()) != exclude).map(|manager| js::to_string(&manager["name"])).collect()
}

fn assert_update_allowed(name: &str, allow_during_update_all: bool) -> Result<(), String> {
    if state().update_all && !allow_during_update_all { return Err("update blocked while update-all is in progress".into()); }
    if name != "backend" && updating("backend") { return Err("update blocked while backend update is in progress".into()); }
    if name == "backend" {
        let active = updating_names(Some("backend"));
        if !active.is_empty() { return Err(format!("backend update blocked while another update is in progress: {}", active.join(", "))); }
    }
    if updating(name) { return Err(format!("update manager '{name}' is already updating")); }
    Ok(())
}

// --- git ----------------------------------------------------------------------------------------------------

async fn git_value(repo: &Path, args: &[&str]) -> Option<String> {
    let mut full = vec!["-C", repo.to_str()?];
    full.extend_from_slice(args);
    run("git", &full, None).await.ok().filter(|value| !value.is_empty())
}

async fn ensure_git_repository(name: &str, config: &ManagerConfig) -> Result<(), String> {
    let Some(path) = &config.path else { return Err(format!("update manager '{name}' has git configured but no path")) };
    let Some(git) = &config.git else { return Err(format!("update manager '{name}' has no git URL configured")) };
    if !path.exists() {
        if let Some(parent) = path.parent() { std::fs::create_dir_all(parent).map_err(|error| error.to_string())?; }
        log::notice(&format!("update manager '{name}' target missing, cloning {git} to {}", path.display()));
        return run("git", &["clone", git, &path.to_string_lossy()], None).await.map(|_| ());
    }
    if std::fs::read_dir(path).map_err(|error| error.to_string())?.next().is_none() {
        log::notice(&format!("update manager '{name}' target is empty, cloning {git} to {}", path.display()));
        return run("git", &["clone", git, "."], Some(path)).await.map(|_| ());
    }
    if !path.join(".git").exists() { return Err(format!("update manager '{name}' target '{}' exists but is not a git repository", path.display())); }
    Ok(())
}

async fn check_git(name: &str, config: &ManagerConfig) -> Result<Map<String, Value>, String> {
    let Some(path) = &config.path else { return Err(format!("update manager '{name}' has git configured but no path")) };
    ensure_git_repository(name, config).await?;
    let path_text = path.to_string_lossy().into_owned();

    // The configured URL also repairs/adds the origin.
    let origin = git_value(path, &["remote", "get-url", "origin"]).await;
    match (&origin, &config.git) {
        (None, Some(git)) => { run("git", &["-C", &path_text, "remote", "add", "origin", git], None).await?; }
        (Some(current), Some(git)) if current != git => { run("git", &["-C", &path_text, "remote", "set-url", "origin", git], None).await?; }
        _ => {}
    }
    run("git", &["-C", &path_text, "fetch", "--quiet", "--prune"], None).await?;

    let head = git_value(path, &["rev-parse", "HEAD"]).await;
    let upstream = git_value(path, &["rev-parse", "@{u}"]).await;
    let version = git_value(path, &["describe", "--tags", "--always", "--dirty"]).await;
    let latest_version = match &upstream { Some(upstream) => git_value(path, &["describe", "--tags", "--always", upstream]).await, None => None };
    let Some(head) = head else { return Err(format!("could not read current git commit for '{name}'")) };
    let Some(upstream) = upstream else { return Err(format!("git repository '{name}' has no upstream branch")) };

    let mut result = Map::new();
    result.insert("name".into(), json!(name));
    result.insert("type".into(), json!("git"));
    if let Some(version) = version { result.insert("current_version".into(), json!(version)); }
    if let Some(version) = latest_version { result.insert("latest_version".into(), json!(version)); }
    result.insert("commit".into(), json!(head.chars().take(8).collect::<String>()));
    result.insert("latest_commit".into(), json!(upstream.chars().take(8).collect::<String>()));
    result.insert("update_available".into(), json!(head != upstream));
    result.insert("checking".into(), json!(false));
    result.insert("updating".into(), json!(false));
    Ok(result)
}

// --- apt ----------------------------------------------------------------------------------------------------

/// `(installed, candidate)` of `apt-cache policy` (TS `parseAptPolicy`).
fn parse_apt_policy(policy: &str) -> (Option<String>, Option<String>) {
    let field = |label: &str| policy.lines().find_map(|line| line.trim_start().strip_prefix(label)).map(|value| value.trim().to_owned()).filter(|value| !value.is_empty() && value != "(none)");
    (field("Installed:"), field("Candidate:"))
}

async fn refresh_apt_cache() {
    // The existing cache is still worth checking when passwordless sudo is not available.
    if let Err(error) = run("sudo", &["-n", "apt-get", "update", "-qq"], None).await { log::warn(&format!("apt cache refresh failed: {error}")); }
}

fn version_state(name: &str, kind: &str, current: Option<String>, latest: Option<String>) -> Map<String, Value> {
    let available = matches!((&current, &latest), (Some(current), Some(latest)) if current != latest);
    let mut result = Map::new();
    result.insert("name".into(), json!(name));
    result.insert("type".into(), json!(kind));
    if let Some(current) = current { result.insert("current_version".into(), json!(current)); }
    if let Some(latest) = latest { result.insert("latest_version".into(), json!(latest)); }
    result.insert("update_available".into(), json!(available));
    result.insert("checking".into(), json!(false));
    result.insert("updating".into(), json!(false));
    result
}

async fn check_apt(name: &str, config: &ManagerConfig) -> Result<Map<String, Value>, String> {
    let Some(package) = &config.package else { return Err(format!("update manager '{name}' has no package configured")) };
    let (installed, candidate) = parse_apt_policy(&run("apt-cache", &["policy", package], None).await?);
    Ok(version_state(name, "apt", installed, candidate))
}

/// Entries of `apt list --upgradable` (TS `parseAptUpgradable`): `package/source version arch [upgradable from: old]`.
fn parse_apt_upgradable(output: &str) -> Vec<Value> {
    static PATTERN: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^([^/]+)/\S+\s+(\S+)\s+\S+\s+\[upgradable from:\s*([^\]]+)\]$").expect("static pattern"));
    output.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with("Listing...")).filter_map(|line| {
        let found = PATTERN.captures(line)?;
        Some(json!({"package": &found[1], "current_version": &found[3], "latest_version": &found[2]}))
    }).collect()
}

async fn check_system_apt(excluded: &BTreeSet<String>) -> Result<Map<String, Value>, String> {
    let mut updates: Vec<Value> = parse_apt_upgradable(&run("apt", &["list", "--upgradable"], None).await?).into_iter().filter(|entry| !excluded.contains(entry["package"].as_str().unwrap_or_default())).collect();
    updates.sort_by_key(|entry| entry["package"].as_str().unwrap_or_default().to_lowercase());
    let mut result = Map::new();
    result.insert("name".into(), json!("system"));
    result.insert("type".into(), json!("apt"));
    result.insert("update_available".into(), json!(!updates.is_empty()));
    result.insert("updates".into(), Value::Array(updates));
    result.insert("checking".into(), json!(false));
    result.insert("updating".into(), json!(false));
    Ok(result)
}

async fn run_apt(name: &str, packages: &[String]) -> Result<(), String> {
    let tracker = Arc::new(Mutex::new(AptTracker::new(packages.len())));
    let callback_name = name.to_owned();
    let callback: LineCallback = Arc::new(move |line, _| {
        let progress = tracker.lock().unwrap_or_else(|e| e.into_inner()).on_line(line);
        if let Some(progress) = progress { set_progress(&callback_name, progress); }
    });
    set_progress(name, Progress { stage: "preparing", percent: Some(0.0), package_total: Some(packages.len()), ..Progress::default() });
    let mut args = vec!["-n", "apt-get", "install", "-y", "--only-upgrade"];
    args.extend(AptTracker::args());
    args.extend(packages.iter().map(String::as_str));
    run_streaming("sudo", &args, None, &AptTracker::env(), callback).await.map(|_| ())
}

// --- ollama and piper ------------------------------------------------------------------------------------------

fn ollama_binary() -> PathBuf { home().join(".local/share/streambot/ollama/bin/ollama") }

/// TS `parseOllamaVersion`.
fn parse_ollama_version(text: &str) -> Option<String> {
    static PATTERN: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)(?:ollama\s+version(?:\s+is)?\s+|version\s+)?v?(\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?)").expect("static pattern"));
    PATTERN.captures(text).map(|found| found[1].to_owned())
}

async fn installed_ollama_version() -> Option<String> {
    let binary = ollama_binary();
    if !binary.exists() { return None; }
    parse_ollama_version(&run(&binary.to_string_lossy(), &["--version"], None).await.ok()?)
}

/// The version of the newest GitHub release of `repo` (the redirect target of `releases/latest`).
async fn latest_release(repo: &str) -> Result<Option<String>, String> {
    static TAG: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"/tag/v?([^/?#]+)$").expect("static pattern"));
    let url = run("curl", &["-fsSL", "-L", "-o", "/dev/null", "-w", "%{url_effective}", &format!("https://github.com/{repo}/releases/latest")], None).await?;
    Ok(TAG.captures(&url).map(|found| found[1].to_owned()))
}

async fn check_ollama(name: &str) -> Result<Map<String, Value>, String> {
    let (current, latest) = tokio::join!(installed_ollama_version(), latest_release("ollama/ollama"));
    Ok(version_state(name, "ollama", current, latest?))
}

fn piper_root() -> PathBuf { home().join(".local/share/streambot/tts") }

/// Installs from before version tracking have no `.version`; they all came from the fixed 2023.11.14-2 archive.
fn installed_piper_version() -> Option<String> {
    if !piper_root().join("piper").exists() { return None; }
    Some(std::fs::read_to_string(piper_root().join(".version")).ok().map(|text| text.trim().to_owned()).filter(|text| !text.is_empty()).unwrap_or_else(|| "2023.11.14-2".to_owned()))
}

async fn check_piper(name: &str) -> Result<Map<String, Value>, String> {
    Ok(version_state(name, "piper", installed_piper_version(), latest_release("rhasspy/piper").await?))
}

/// TS `getOllamaInstallScript` / `getPiperInstallScript`: the working directory, next to the binary, or the source tree.
pub(crate) fn install_script(file: &str) -> Result<PathBuf, String> { bundled("scripts", file) }

/// A file shipped with the backend (`scripts/…`, `meta/…`): next to the working directory, next to the binary, or in the source tree.
pub(crate) fn bundled(folder: &str, file: &str) -> Result<PathBuf, String> {
    let mut candidates = vec![std::env::current_dir().unwrap_or_default().join(folder).join(file)];
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().skip(1).take(4) { candidates.push(ancestor.join(folder).join(file)); }
    }
    candidates.push(Path::new(env!("CARGO_MANIFEST_DIR")).join(folder).join(file));
    candidates.into_iter().find(|candidate| candidate.exists()).ok_or_else(|| format!("could not find {folder}/{file}"))
}

async fn update_ollama(name: &str) -> Result<(), String> {
    let script = install_script("install_ollama.sh")?;
    log::notice(&format!("updating ollama using {}", script.display()));
    run_install_script(&script.to_string_lossy(), 90.0, progress_callback(name)).await?;
    set_stage(name, "restarting", Some(90.0), None);
    // The update itself succeeded: a failing restart is only a warning.
    if let Err(message) = crate::ollama::restart().await { log::warn(&format!("ollama updated but restart failed: {message}")); }
    Ok(())
}

async fn update_piper(name: &str) -> Result<(), String> {
    let script = install_script("install_tts.sh")?;
    log::notice(&format!("updating piper using {}", script.display()));
    run_install_script(&script.to_string_lossy(), 95.0, progress_callback(name)).await?;
    crate::system::storage::emit_update();
    Ok(())
}

// --- checking -------------------------------------------------------------------------------------------------

async fn check_manager(name: &str, config: &ManagerConfig) -> Result<Map<String, Value>, String> {
    if config.ollama { check_ollama(name).await }
    else if config.piper { check_piper(name).await }
    else if config.package.is_some() { check_apt(name, config).await }
    else { check_git(name, config).await }
}

fn managed_packages(managers: &[(String, ManagerConfig)]) -> BTreeSet<String> { managers.iter().filter_map(|(_, config)| config.package.clone()).collect() }

/// TS `checkUpdates`.
pub async fn check_updates() -> Value {
    let managers = manager_configs();
    let packages = managed_packages(&managers);

    for (name, config) in &managers {
        let previous = manager_state(name);
        let mut next = Map::new();
        next.insert("name".into(), json!(name));
        next.insert("type".into(), json!(manager_type(config)));
        next.extend(carried(&previous, &["current_version", "latest_version", "commit", "latest_commit", "updates"]));
        next.insert("update_available".into(), previous.as_ref().and_then(|p| p.get("update_available").cloned()).unwrap_or(json!(false)));
        next.insert("checking".into(), json!(true));
        next.insert("updating".into(), previous.as_ref().and_then(|p| p.get("updating").cloned()).unwrap_or(json!(false)));
        next.extend(carried(&previous, &["progress"]));
        set_manager(name, next);
    }
    let previous = manager_state("system");
    let mut system = Map::new();
    system.insert("name".into(), json!("system"));
    system.insert("type".into(), json!("apt"));
    system.insert("updates".into(), previous.as_ref().and_then(|p| p.get("updates").cloned()).unwrap_or(json!([])));
    system.insert("update_available".into(), previous.as_ref().and_then(|p| p.get("update_available").cloned()).unwrap_or(json!(false)));
    system.insert("checking".into(), json!(true));
    system.insert("updating".into(), previous.as_ref().and_then(|p| p.get("updating").cloned()).unwrap_or(json!(false)));
    system.extend(carried(&previous, &["progress"]));
    set_manager("system", system);
    emit();

    // System updates are always apt based, so the cache is refreshed even without an apt manager.
    refresh_apt_cache().await;

    let checks = managers.iter().map(|(name, config)| async move {
        let previous = manager_state(name);
        match check_manager(name, config).await {
            Ok(mut result) => {
                result.insert("updating".into(), previous.as_ref().and_then(|p| p.get("updating").cloned()).unwrap_or(json!(false)));
                result.extend(carried(&previous, &["progress"]));
                set_manager(name, result);
            }
            Err(error) => {
                let mut failed = previous.unwrap_or_default();
                failed.insert("name".into(), json!(name));
                failed.insert("type".into(), json!(manager_type(config)));
                failed.insert("update_available".into(), json!(false));
                failed.insert("checking".into(), json!(false));
                failed.insert("updating".into(), json!(false));
                failed.insert("error".into(), json!(error));
                set_manager(name, failed);
                log::warn(&format!("update check failed for {name}: {error}"));
            }
        }
    });
    let system_check = async {
        let previous = manager_state("system");
        match check_system_apt(&packages).await {
            Ok(mut result) => {
                result.insert("updating".into(), previous.as_ref().and_then(|p| p.get("updating").cloned()).unwrap_or(json!(false)));
                result.extend(carried(&previous, &["progress"]));
                set_manager("system", result);
            }
            Err(error) => {
                let mut failed = previous.unwrap_or_default();
                failed.insert("name".into(), json!("system"));
                failed.insert("type".into(), json!("apt"));
                failed.insert("update_available".into(), json!(false));
                failed.insert("checking".into(), json!(false));
                failed.insert("updating".into(), json!(false));
                failed.insert("error".into(), json!(error));
                set_manager("system", failed);
                log::warn(&format!("system update check failed: {error}"));
            }
        }
    };
    tokio::join!(futures_util::future::join_all(checks), system_check);
    emit();
    status()
}

// --- updating -------------------------------------------------------------------------------------------------

async fn run_post_update_action(config: &ManagerConfig) -> Result<(), String> {
    if let Some(reload) = &config.reload { registry::notify("notify_service_reload", json!({"type": reload})); }
    let Some(service) = &config.service else { return Ok(()) };
    if config.user_service { run("systemctl", &["restart", "--user", service], None).await.map(|_| ()) }
    else { run("sudo", &["-n", "systemctl", "restart", service], None).await.map(|_| ()) }
}

/// The base of a manager that starts updating: the old versions stay, `updating` is on.
fn updating_state(name: &str, kind: &str, current: &Option<Map<String, Value>>) -> Map<String, Value> {
    let mut next = Map::new();
    next.insert("name".into(), json!(name));
    next.insert("type".into(), json!(kind));
    next.extend(carried(current, &["current_version", "latest_version", "commit", "latest_commit", "updates"]));
    next.insert("update_available".into(), current.as_ref().and_then(|p| p.get("update_available").cloned()).unwrap_or(json!(false)));
    next.insert("checking".into(), json!(false));
    next.insert("updating".into(), json!(true));
    next
}

async fn update_internal(name: &str, allow_during_update_all: bool) -> Result<Value, String> {
    let managers = manager_configs();
    let is_system = name == "system";
    let config = managers.iter().find(|(known, _)| known == name).map(|(_, config)| config.clone());
    if !is_system && config.is_none() { return Err(format!("unknown update manager '{name}'")); }

    // The backend updates alone (its restart ends this process); the others may update side by side.
    assert_update_allowed(name, allow_during_update_all)?;

    let current = manager_state(name);
    set_manager(name, updating_state(name, if is_system { "apt" } else { manager_type(config.as_ref().expect("checked above")) }, &current));
    emit();

    let result = perform_update(name, is_system, config, &managers, &current).await;
    match result {
        Ok(value) => Ok(value),
        Err(error) => {
            let mut failed = manager_state(name).unwrap_or_default();
            failed.insert("checking".into(), json!(false));
            failed.insert("updating".into(), json!(false));
            failed.remove("progress");
            failed.insert("error".into(), json!(error));
            set_manager(name, failed);
            emit();
            log::error(&format!("update failed for {name}: {error}"));
            Err(error)
        }
    }
}

async fn perform_update(name: &str, is_system: bool, config: Option<ManagerConfig>, managers: &[(String, ManagerConfig)], current: &Option<Map<String, Value>>) -> Result<Value, String> {
    if is_system {
        let packages: Vec<String> = current.as_ref().and_then(|c| c.get("updates")).and_then(Value::as_array).map(|updates| updates.iter().map(|entry| js::to_string(&entry["package"])).collect()).unwrap_or_default();
        if !packages.is_empty() { run_apt(name, &packages).await?; }
        set_stage(name, "verifying", Some(100.0), None);
        let mut checked = check_system_apt(&managed_packages(managers)).await?;
        checked.remove("progress");
        set_manager("system", checked);
        emit();
        log::notice("system update completed");
        return Ok(Value::Object(manager_state("system").unwrap_or_default()));
    }

    let config = config.expect("a manager has a config");
    if config.ollama { update_ollama(name).await?; }
    else if config.piper { update_piper(name).await?; }
    else if let Some(package) = &config.package { run_apt(name, std::slice::from_ref(package)).await?; }
    else {
        let Some(path) = config.path.clone() else { return Err(format!("update manager '{name}' has git configured but no path")) };
        // The pull takes the first part of the bar, npm install the rest.
        let pull_end = if config.npm_install { 50.0 } else { 90.0 };
        set_stage(name, "pulling", Some(0.0), None);
        ensure_git_repository(name, &config).await?;
        let progress_name = name.to_owned();
        let on_line: LineCallback = Arc::new(move |line, _| {
            if let Some((percent, message)) = parse_git_progress(line) { set_stage(&progress_name, "pulling", Some(scale_percent(percent, 0.0, pull_end)), Some(message)); }
        });
        run_streaming("git", &["-C", &path.to_string_lossy(), "pull", "--ff-only", "--progress"], None, &[("LC_ALL", "C"), ("LANG", "C")], on_line).await?;

        if config.npm_install {
            set_stage(name, "dependencies", Some(pull_end), Some("npm ci --omit=dev".into()));
            log::notice(&format!("running production npm install in {}", path.display()));
            let progress_name = name.to_owned();
            // npm has no machine readable progress: its output is shown.
            let on_line: LineCallback = Arc::new(move |line, _| set_stage(&progress_name, "dependencies", None, Some(line.to_owned())));
            run_streaming("npm", &["ci", "--omit=dev", "--no-progress"], Some(&path), &[], on_line).await?;
        }
    }

    set_stage(name, "verifying", Some(95.0), None);
    let mut checked = check_manager(name, &config).await?;

    if config.service.is_some() || config.reload.is_some() {
        // Marked as updating until the restart is done, so the progress stays visible.
        let mut restarting = checked.clone();
        restarting.insert("updating".into(), json!(true));
        restarting.insert("progress".into(), Progress::stage("restarting").percent(98.0).to_value());
        set_manager(name, restarting);
        emit();
    }

    log::notice(&format!("update completed for {name}"));
    run_post_update_action(&config).await?;

    checked.insert("updating".into(), json!(false));
    set_manager(name, checked);
    emit();
    Ok(Value::Object(manager_state(name).unwrap_or_default()))
}

/// TS `updateManager`.
pub async fn update_manager(name: &str) -> Result<Value, String> { update_internal(name, false).await }

/// TS `updateAllManagers`: system and the other managers one after the other (they may share apt/dpkg),
/// the backend last because its restart can end the request.
pub async fn update_all() -> Result<Value, String> {
    {
        let mut state = state();
        if state.update_all { return Err("update-all is already in progress".into()); }
        let active = state.managers.values().filter(|manager| manager["updating"] == json!(true)).map(|manager| js::to_string(&manager["name"])).collect::<Vec<_>>();
        if !active.is_empty() { return Err(format!("update-all blocked while another update is in progress: {}", active.join(", "))); }
        state.update_all = true;
    }
    let result = update_all_inner().await;
    state().update_all = false;
    Ok(result)
}

async fn update_all_inner() -> Value {
    let (mut attempted, mut updated, mut skipped): (Vec<String>, Vec<String>, Vec<String>) = Default::default();
    let mut failed = Map::new();
    let checked = check_updates().await;
    let managers = manager_configs();
    let ordered: Vec<String> = std::iter::once("system".to_owned()).chain(managers.iter().map(|(name, _)| name.clone()).filter(|name| name != "backend" && name != "system")).collect();

    for name in ordered {
        if checked[&name]["update_available"] != json!(true) { skipped.push(name); continue; }
        attempted.push(name.clone());
        match update_internal(&name, true).await { Ok(_) => updated.push(name), Err(error) => { failed.insert(name, json!(error)); } }
    }

    // The backend is always the last attempt: its restart can terminate the current request.
    if checked["backend"]["update_available"] != json!(true) { skipped.push("backend".into()); }
    else {
        attempted.push("backend".into());
        match update_internal("backend", true).await { Ok(_) => updated.push("backend".into()), Err(error) => { failed.insert("backend".into(), json!(error)); } }
    }
    json!({"attempted": attempted, "updated": updated, "skipped": skipped, "failed": failed, "backend_last": true})
}

/// TS `initializeUpdateManager`: a check right away, then every 24 hours.
pub fn init() {
    {
        let mut state = state();
        if state.initialized { return; }
        state.initialized = true;
    }
    log::regular("initial update manager");
    runtime::spawn(async {
        check_updates().await;
        loop {
            tokio::time::sleep(CHECK_INTERVAL).await;
            check_updates().await;
        }
    });
}

pub fn register_apis() -> Result<(), String> {
    let result = |outcome: Result<Value, String>| match outcome { Ok(value) => value, Err(error) => json!({"error": error}) };
    register(FnApi::get("system/update", "update", move |data| async move {
        if data["action"] == "check" { return check_updates().await; }
        if data["action"] == "all" { return result(update_all().await); }
        if !js::truthy(&data["name"]) { return json!({"error": "update manager name is required"}); }
        result(update_manager(&js::to_string(&data["name"])).await)
    }))?;
    register(FnApi::post("system/update/all", "update_all", move |_| async move { result(update_all().await) }))?;
    register(FnApi::get("system/update/refresh", "update_refresh", |_| async { check_updates().await }))?;
    register(FnApi::get("system/update/state", "update_state", |_| async { status() }))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use runner::{Command, Runner};

    /// Pretends to be the machine: answers by command line, records every call.
    struct Fake { calls: Mutex<Vec<String>>, answers: Vec<(&'static str, Result<&'static str, &'static str>)> }

    impl Fake {
        fn install(answers: Vec<(&'static str, Result<&'static str, &'static str>)>) -> Arc<Fake> {
            let fake = Arc::new(Fake { calls: Mutex::new(Vec::new()), answers });
            let shared = fake.clone();
            let runner: Runner = Arc::new(move |command: Command| {
                let fake = shared.clone();
                Box::pin(async move {
                    let line = format!("{} {}", command.program, command.args.join(" "));
                    fake.calls.lock().unwrap().push(line.clone());
                    match fake.answers.iter().find(|(needle, _)| line.contains(needle)) {
                        Some((_, Ok(output))) => {
                            if let Some(on_line) = &command.on_line { for part in output.lines() { on_line(part, false); } }
                            Ok((*output).to_owned())
                        }
                        Some((_, Err(error))) => Err((*error).to_owned()),
                        None => Err(format!("fake: unexpected {line}")),
                    }
                }) as runner::RunFuture
            });
            runner::set_runner(Some(runner));
            fake
        }
        fn calls(&self) -> Vec<String> { self.calls.lock().unwrap().clone() }
    }

    /// The update state is global: the tests that use it run one after the other.
    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn reset() { *state() = State::default(); *TEST_HOME.lock().unwrap() = None; }

    /// A temp home for the test; `reset()` drops the override again.
    fn temp_home() -> PathBuf {
        let home = std::env::temp_dir().join(format!("streambot-update-home-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&home).unwrap();
        *TEST_HOME.lock().unwrap() = Some(home.clone());
        home
    }

    #[test]
    fn apt_output_is_parsed() {
        assert_eq!(parse_apt_policy("pkg:\n  Installed: 1.0\n  Candidate: 1.2\n"), (Some("1.0".into()), Some("1.2".into())));
        assert_eq!(parse_apt_policy("  Installed: (none)\n  Candidate: 1.2"), (None, Some("1.2".into())));
        let list = "Listing... Done\nlibfoo/stable 2.0 amd64 [upgradable from: 1.0]\nbar/stable,now 3 all [installed]\n";
        assert_eq!(parse_apt_upgradable(list), vec![json!({"package": "libfoo", "current_version": "1.0", "latest_version": "2.0"})]);
        assert_eq!(parse_ollama_version("ollama version is 0.5.4"), Some("0.5.4".into()));
        assert_eq!(parse_ollama_version("nothing"), None);
    }

    #[test]
    fn paths_are_expanded_and_cleaned() {
        let _serial = SERIAL.blocking_lock();
        reset();
        let home = temp_home();
        assert_eq!(normalize_path("$HOME/x/../y"), home.join("y"));
        assert_eq!(normalize_path("~"), home);
        reset();
        assert_eq!(normalize_path("/a/./b"), PathBuf::from("/a/b"));
    }

    #[test]
    fn the_defaults_are_the_managers() {
        let _serial = SERIAL.blocking_lock();
        reset();
        let home = temp_home();
        let managers = manager_configs();
        let names: Vec<&str> = managers.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(&names[..6], ["backend", "touch", "overlay", "admin", "ollama", "piper"]);
        let backend = &managers[0].1;
        assert_eq!((backend.package.as_deref(), backend.service.as_deref(), backend.user_service, backend.npm_install, backend.path.clone()), (Some("streambot-backend"), Some("streambotbackend"), false, false, None));
        assert_eq!((manager_type(backend), manager_type(&managers[1].1), manager_type(&managers[4].1), manager_type(&managers[5].1)), ("apt", "apt", "ollama", "piper"));
        reset();
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn updates_do_not_overlap() {
        let _serial = SERIAL.blocking_lock();
        reset();
        set_manager("overlay", json!({"name": "overlay", "updating": true}).as_object().unwrap().clone());
        assert_eq!(assert_update_allowed("overlay", false).unwrap_err(), "update manager 'overlay' is already updating");
        assert_eq!(assert_update_allowed("backend", false).unwrap_err(), "backend update blocked while another update is in progress: overlay");
        assert!(assert_update_allowed("admin", false).is_ok());
        reset();
        set_manager("backend", json!({"name": "backend", "updating": true}).as_object().unwrap().clone());
        assert_eq!(assert_update_allowed("admin", false).unwrap_err(), "update blocked while backend update is in progress");
        state().update_all = true;
        assert_eq!(assert_update_allowed("admin", false).unwrap_err(), "update blocked while update-all is in progress");
        reset();
    }

    #[tokio::test]
    async fn a_check_reports_every_manager_and_keeps_failures_apart() {
        let _serial = SERIAL.lock().await;
        reset();
        let home = temp_home();
        let fake = Fake::install(vec![
            ("apt-get update", Ok("")),
            ("apt-cache policy streambot-touch", Ok("  Installed: 1.0\n  Candidate: 1.1\n")),
            ("apt-cache policy streambot-backend", Err("apt-cache: not available")),
            ("apt list --upgradable", Ok("Listing...\nlibfoo/stable 2.0 amd64 [upgradable from: 1.0]\nstreambot-touch/stable 1.1 amd64 [upgradable from: 1.0]\n")),
            ("releases/latest", Err("curl: no network")),
            ("git", Err("git is not available")),
        ]);
        let result = check_updates().await;
        assert_eq!(result["touch"]["update_available"], true);
        assert_eq!((result["touch"]["current_version"].clone(), result["touch"]["latest_version"].clone()), (json!("1.0"), json!("1.1")));
        // The system list leaves out packages that a manager owns.
        assert_eq!(result["system"]["updates"], json!([{"package": "libfoo", "current_version": "1.0", "latest_version": "2.0"}]));
        assert_eq!(result["backend"]["error"], "apt-cache: not available");
        assert_eq!((result["backend"]["update_available"].clone(), result["backend"]["checking"].clone()), (json!(false), json!(false)));
        assert_eq!(result["ollama"]["error"], "curl: no network");
        let keys: Vec<&String> = result.as_object().unwrap().keys().collect();
        assert_eq!(&keys[..7], ["backend", "touch", "overlay", "admin", "ollama", "piper", "system"]);
        assert!(fake.calls().iter().any(|call| call == "sudo -n apt-get update -qq"));
        runner::set_runner(None);
        let _ = std::fs::remove_dir_all(&home);
        reset();
    }

    #[tokio::test]
    async fn an_apt_manager_updates_and_verifies() {
        let _serial = SERIAL.lock().await;
        reset();
        let home = temp_home();
        let fake = Fake::install(vec![
            ("apt-get install", Ok("pmstatus:streambot-touch:50.0:Unpacking streambot-touch")),
            ("apt-cache policy streambot-touch", Ok("  Installed: 1.1\n  Candidate: 1.1\n")),
            ("systemctl restart", Ok("")),
        ]);
        let result = update_manager("touch").await.unwrap();
        assert_eq!((result["update_available"].clone(), result["updating"].clone(), result["current_version"].clone()), (json!(false), json!(false), json!("1.1")));
        let calls = fake.calls();
        assert_eq!(calls[0], "sudo -n apt-get install -y --only-upgrade -o APT::Status-Fd=1 streambot-touch");
        assert_eq!(calls.last().unwrap(), "sudo -n systemctl restart streambottouch");
        assert!(update_manager("nope").await.unwrap_err().contains("unknown update manager 'nope'"));
        runner::set_runner(None);
        let _ = std::fs::remove_dir_all(&home);
        reset();
    }

    #[tokio::test]
    async fn an_apt_manager_broadcasts_progress_before_the_update_finishes() {
        let _serial = SERIAL.lock().await;
        reset();
        let home = temp_home();
        let runner: Runner = Arc::new(|command| Box::pin(async move {
            let line = format!("{} {}", command.program, command.args.join(" "));
            if line.contains("apt-get install") {
                if let Some(on_line) = &command.on_line { on_line("pmstatus:streambot-touch:50.0:Unpacking streambot-touch", false); }
                tokio::time::sleep(Duration::from_millis(350)).await;
                Ok(String::new())
            } else if line.contains("apt-cache policy streambot-touch") {
                Ok("  Installed: 1.1\n  Candidate: 1.1\n".to_owned())
            } else if line.contains("systemctl restart") {
                Ok(String::new())
            } else {
                Err(format!("fake: unexpected {line}"))
            }
        }));
        runner::set_runner(Some(runner));
        let mut updates = registry::get().subscribe();
        let update = tokio::spawn(update_manager("touch"));
        let progress = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let update = updates.recv().await.unwrap();
                if update.method == "notify_update_manager" && update.data["touch"]["progress"]["stage"] == json!("installing") {
                    break update.data["touch"]["progress"].clone();
                }
            }
        }).await.unwrap();
        assert_eq!(progress["percent"], json!(70));
        update.await.unwrap().unwrap();
        runner::set_runner(None);
        reset();
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn the_admin_git_manager_emits_progress_for_a_quick_pull() {
        let _serial = SERIAL.lock().await;
        reset();
        let home = temp_home();
        let repository = home.join(".local/share/streambot/stream-overlord-admin");
        std::fs::create_dir_all(repository.join(".git")).unwrap();
        let runner: Runner = Arc::new(|command| Box::pin(async move {
            let line = format!("{} {}", command.program, command.args.join(" "));
            if line.contains("pull --ff-only --progress") {
                if let Some(on_line) = &command.on_line {
                    on_line("remote: Counting objects: 100% (4/4), done.", true);
                    on_line("Receiving objects:  50% (2/4), 1.2 KiB | 1.2 MiB/s", true);
                }
                Ok(String::new())
            } else if line.contains("remote get-url origin") {
                Ok("https://github.com/eliteSchwein/streambot-local-admin-frontend.git".into())
            } else if line.contains("fetch --quiet --prune") {
                Ok(String::new())
            } else if line.contains("rev-parse HEAD") {
                Ok("1234567890abcdef".into())
            } else if line.contains("rev-parse @{u}") {
                Ok("abcdef1234567890".into())
            } else if line.contains("describe --tags --always --dirty") {
                Ok("v1.0.0".into())
            } else if line.contains("describe --tags --always abcdef1234567890") {
                Ok("v1.1.0".into())
            } else {
                Err(format!("fake: unexpected {line}"))
            }
        }));
        runner::set_runner(Some(runner));
        let mut updates = registry::get().subscribe();
        let update = tokio::spawn(update_manager("admin"));
        let progress = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let update = updates.recv().await.unwrap();
                if update.method == "notify_update_manager"
                    && update.data["admin"]["progress"]["stage"] == json!("pulling")
                    && update.data["admin"]["progress"]["message"].is_string()
                {
                    break update.data["admin"]["progress"].clone();
                }
            }
        }).await.unwrap();
        assert_eq!(progress["percent"].as_f64(), Some(4.5));
        assert_eq!(progress["message"], json!("remote: Counting objects: 100% (4/4)"));
        update.await.unwrap().unwrap();
        runner::set_runner(None);
        reset();
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn the_backend_updates_through_apt_and_restarts_its_system_service() {
        let _serial = SERIAL.lock().await;
        reset();
        let home = temp_home();
        let fake = Fake::install(vec![
            ("apt-get install", Ok("")),
            ("apt-cache policy streambot-backend", Ok("  Installed: 2.1\n  Candidate: 2.1\n")),
            ("systemctl restart", Ok("")),
        ]);
        let result = update_manager("backend").await.unwrap();
        assert_eq!((result["type"].clone(), result["current_version"].clone(), result["updating"].clone()), (json!("apt"), json!("2.1"), json!(false)));
        let calls = fake.calls();
        assert_eq!(calls[0], "sudo -n apt-get install -y --only-upgrade -o APT::Status-Fd=1 streambot-backend");
        assert_eq!(calls.last().unwrap(), "sudo -n systemctl restart streambotbackend");
        runner::set_runner(None);
        let _ = std::fs::remove_dir_all(&home);
        reset();
    }

    #[tokio::test]
    async fn a_failed_update_is_recorded_and_returned() {
        let _serial = SERIAL.lock().await;
        reset();
        let home = temp_home();
        Fake::install(vec![("apt-get install", Err("Command failed (exit code 100): sudo"))]);
        let error = update_manager("touch").await.unwrap_err();
        assert!(error.contains("exit code 100"));
        let touch = status()["touch"].clone();
        assert_eq!((touch["updating"].clone(), touch["error"].clone(), touch.get("progress").cloned()), (json!(false), json!(error), None));
        runner::set_runner(None);
        let _ = std::fs::remove_dir_all(&home);
        reset();
    }

    #[tokio::test]
    async fn update_all_updates_what_is_available_and_skips_the_rest() {
        let _serial = SERIAL.lock().await;
        reset();
        let home = temp_home();
        let fake = Fake::install(vec![
            ("apt-get update", Ok("")),
            ("apt list --upgradable", Ok("Listing...\n")),
            ("releases/latest", Err("offline")),
            ("apt-cache policy streambot-touch", Ok("  Installed: 1.0\n  Candidate: 1.1\n")),
            ("apt-get install", Ok("")),
            ("remote get-url", Ok("https://github.com/eliteSchwein/stream-overlord.git")),
            ("git", Err("not a repository")),
            ("systemctl", Ok("")),
        ]);
        let result = update_all().await.unwrap();
        assert_eq!(result["backend_last"], true);
        assert!(result["attempted"].as_array().unwrap().iter().any(|name| name == "touch"));
        assert_eq!((result["updated"].clone(), result["failed"].clone()), (json!(["touch"]), json!({})), "{result}");
        assert!(result["skipped"].as_array().unwrap().iter().any(|name| name == "backend"));
        assert!(!state().update_all);
        let _ = fake.calls();
        runner::set_runner(None);
        let _ = std::fs::remove_dir_all(&home);
        reset();
    }
}
