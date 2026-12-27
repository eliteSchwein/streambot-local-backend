//! Text to speech with Piper (TS TTShelper): install/purge the runtime, download the configured
//! voices from the piper-voices repository, list the available ones and speak through the
//! Streambot `tts` sink. A speech belongs to an event, so deleting the chat message stops it.
use crate::{abstracts::macro_task::{TaskFuture, Variables}, audio, config::settings, internal::{log, runtime}, macros::{self, js, template}, server::registry, update::runner};
use serde_json::{json, Map, Value};
use std::{collections::HashMap, path::{Path, PathBuf}, process::Stdio, sync::{Arc, LazyLock, Mutex}, time::Duration};
use tokio::sync::Notify;

const HF_REPO: &str = "rhasspy/piper-voices";
const HF_REV: &str = "main";
const DEFAULT_SAMPLE_RATE: u64 = 22050;
const VOICE_REFRESH: Duration = Duration::from_secs(3600);

static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| reqwest::Client::builder().timeout(Duration::from_secs(120)).build().expect("http client"));
static VOICES: LazyLock<Mutex<Map<String, Value>>> = LazyLock::new(|| Mutex::new(Map::new()));
/// The speech of an event: notified to stop it.
static ACTIVE: LazyLock<Mutex<HashMap<String, Arc<Notify>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static INSTALL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn emit_storage_update() { crate::system::storage::emit_update(); }

pub fn root() -> PathBuf { std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(".")).join(".local/share/streambot/tts") }
fn piper_binary() -> PathBuf { root().join("piper") }
fn models_directory() -> PathBuf { root().join("models") }
pub fn is_installed() -> bool { piper_binary().exists() }

fn tts_settings() -> Value { settings::section("tts") }

// --- configuration ------------------------------------------------------------------------------------------

fn strip_onnx(voice: &str) -> String {
    let trimmed = voice.trim();
    if trimmed.len() >= 5 && trimmed[trimmed.len() - 5..].eq_ignore_ascii_case(".onnx") { trimmed[..trimmed.len() - 5].to_owned() } else { trimmed.to_owned() }
}

/// TS `getConfiguredTtsVoices`: locale -> voices (single values allowed, `.onnx` dropped, no duplicates).
pub fn configured_voices(tts: &Value) -> Vec<(String, Vec<String>)> {
    let Some(configured) = tts.get("voices").and_then(Value::as_object) else { return Vec::new() };
    let mut result = Vec::new();
    for (locale, raw) in configured {
        let locale = locale.trim().to_owned();
        if locale.is_empty() { continue; }
        let list = match raw { Value::Array(list) => list.clone(), other => vec![other.clone()] };
        let mut voices: Vec<String> = Vec::new();
        for voice in list {
            let voice = strip_onnx(&if voice.is_null() { String::new() } else { js::to_string(&voice) });
            if !voice.is_empty() && !voices.contains(&voice) { voices.push(voice); }
        }
        if !voices.is_empty() { result.push((locale, voices)); }
    }
    result
}

fn model_sample_rate(model: &Path) -> u64 {
    let name = model.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let config = PathBuf::from(format!("{}.json", model.display()));
    if !config.exists() { log::warn(&format!("TTS model config missing for {name}; using {DEFAULT_SAMPLE_RATE} Hz")); return DEFAULT_SAMPLE_RATE; }
    match std::fs::read_to_string(&config).map_err(|error| error.to_string()).and_then(|text| serde_json::from_str::<Value>(&text).map_err(|error| error.to_string())) {
        Ok(parsed) => {
            let rate = js::to_number(&parsed["audio"]["sample_rate"]);
            if rate.is_finite() && rate > 0.0 { return rate.round() as u64; }
            log::warn(&format!("TTS model config has no valid audio.sample_rate for {name}; using {DEFAULT_SAMPLE_RATE} Hz"));
        }
        Err(error) => log::warn(&format!("TTS model config could not be read for {name}: {error}; using {DEFAULT_SAMPLE_RATE} Hz")),
    }
    DEFAULT_SAMPLE_RATE
}

// --- the voice repository ---------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
struct Entry { path: String, is_file: bool }

/// The `rel="next"` url of a `Link` header.
fn next_link(header: &str) -> Option<String> {
    let part = header.split(',').map(str::trim).find(|part| { let part = part.trim_end_matches('"'); part.ends_with("rel=next") || part.ends_with("rel=\"next") })?;
    let (start, end) = (part.find('<')?, part.find('>')?);
    (start < end).then(|| part[start + 1..end].to_owned())
}

/// Pages of the repository tree; the callers stop reading when they found what they need.
struct Tree { next: Option<String> }

impl Tree {
    fn new() -> Self { Self { next: Some(format!("https://huggingface.co/api/models/{HF_REPO}/tree/{HF_REV}?recursive=1")) } }

    async fn page(&mut self) -> Option<Vec<Entry>> {
        let url = self.next.take()?;
        let response = match HTTP.get(&url).header("Accept", "application/json").send().await {
            Ok(response) => response,
            Err(error) => { log::error(&format!("HF tree fetch failed: {error}")); return None; }
        };
        if !response.status().is_success() { log::error(&format!("HF tree fetch failed: {}", response.status())); log::debug(&url); return None; }
        self.next = response.headers().get("link").and_then(|value| value.to_str().ok()).and_then(next_link);
        let body: Value = response.json().await.ok()?;
        let entries = body.as_array()?;
        Some(entries.iter().filter_map(|entry| Some(Entry { path: entry["path"].as_str()?.to_owned(), is_file: entry["type"] == "file" })).collect())
    }
}

async fn download_file(repo_path: &str, destination: &Path) -> Result<(), String> {
    let url = format!("https://huggingface.co/{HF_REPO}/resolve/{HF_REV}/{repo_path}");
    let mut response = HTTP.get(&url).send().await.map_err(|error| error.to_string())?;
    if !response.status().is_success() { return Err(format!("download failed {} for {repo_path}", response.status())); }
    // Written beside the target and renamed: an aborted download is never taken for a voice.
    let partial = PathBuf::from(format!("{}.part", destination.display()));
    let result = async {
        use tokio::io::AsyncWriteExt;
        let mut file = tokio::fs::File::create(&partial).await.map_err(|error| error.to_string())?;
        while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? { file.write_all(&chunk).await.map_err(|error| error.to_string())?; }
        file.flush().await.map_err(|error| error.to_string())
    }.await;
    match result {
        Ok(()) => std::fs::rename(&partial, destination).map_err(|error| error.to_string()),
        Err(error) => { let _ = std::fs::remove_file(&partial); Err(error) }
    }
}

#[derive(Debug, PartialEq)]
struct Voice { onnx: String, json: String, basename: String }

/// What a voice setting asks the repository for: a bare name matches by file name, `folder/name` by path.
struct Query { explicit: Option<String>, desired: String }

impl Query {
    fn new(setting: &str) -> Self {
        let base = setting.rsplit('/').next().unwrap_or(setting);
        let desired = if base.ends_with(".onnx") { base.to_owned() } else { format!("{base}.onnx") };
        let explicit = setting.contains('/').then(|| (if setting.ends_with(".onnx") { setting.to_owned() } else { format!("{setting}.onnx") }).trim_start_matches('/').to_owned());
        Self { explicit, desired }
    }

    /// Feeds one tree entry; true once both files were seen.
    fn feed(&self, entry: &Entry, onnx: &mut Option<String>, json: &mut Option<String>) -> bool {
        if !entry.is_file { return false; }
        if let Some(explicit) = &self.explicit {
            if onnx.is_none() && entry.path == *explicit { *onnx = Some(entry.path.clone()); }
            if json.is_none() && entry.path == format!("{explicit}.json") { *json = Some(entry.path.clone()); }
        } else {
            if onnx.is_none() && (entry.path.ends_with(&format!("/{}", self.desired)) || entry.path == self.desired) { *onnx = Some(entry.path.clone()); }
            let wanted = format!("{}.json", self.desired);
            if json.is_none() && (entry.path.ends_with(&format!("/{wanted}")) || entry.path == wanted) { *json = Some(entry.path.clone()); }
        }
        onnx.is_some() && json.is_some()
    }
}

async fn resolve_voice(setting: &str) -> Option<Voice> {
    let query = Query::new(setting);
    let (mut onnx, mut json) = (None, None);
    let mut tree = Tree::new();
    'pages: while let Some(entries) = tree.page().await {
        for entry in entries { if query.feed(&entry, &mut onnx, &mut json) { break 'pages; } }
    }
    let Some(onnx) = onnx else { log::warn(&format!("TTS voice '{setting}' not found in {HF_REPO}@{HF_REV}")); return None };
    let json = json.unwrap_or_else(|| format!("{onnx}.json"));
    let basename = onnx.rsplit('/').next().unwrap_or(&onnx).to_owned();
    Some(Voice { onnx, json, basename })
}

/// TS `downloadVoice`: the configured voices (of one locale) that are not on disk yet.
pub async fn download_voices(locale: Option<&str>) {
    let tts = tts_settings();
    let entries: Vec<(String, String)> = configured_voices(&tts).into_iter().filter(|(configured, _)| locale.is_none_or(|wanted| wanted == configured))
        .flat_map(|(configured, voices)| voices.into_iter().map(move |voice| (configured.clone(), voice))).collect();
    if entries.is_empty() || !js::truthy(&tts["enabled"]) { return; }
    if !is_installed() { log::notice("TTS voice download skipped: TTS is not installed"); return; }

    let mut changed = false;
    let result: Result<(), String> = async {
        std::fs::create_dir_all(models_directory()).map_err(|error| error.to_string())?;
        for (configured, voice) in entries {
            let Some(resolved) = resolve_voice(&voice).await else { continue };
            let onnx = models_directory().join(&resolved.basename);
            let json = PathBuf::from(format!("{}.json", onnx.display()));
            let (need_onnx, need_json) = (!onnx.exists(), !json.exists());
            if !need_onnx && !need_json { log::notice(&format!("TTS voice already present: {configured} -> {voice}")); continue; }
            log::notice(&format!("Downloading TTS voice {configured} -> {voice}"));
            if need_onnx { download_file(&resolved.onnx, &onnx).await?; changed = true; }
            if need_json { download_file(&resolved.json, &json).await?; changed = true; }
        }
        Ok(())
    }.await;
    if let Err(error) = result { log::warn(&format!("TTS voice download failed: {error}")); }
    if changed { emit_storage_update(); }
}

/// The model name of a file in the models folder (`x.onnx` and `x.onnx.json` both belong to `x`).
fn model_name(file: &str) -> Option<String> {
    let lower = file.to_lowercase();
    if lower.ends_with(".onnx.json") { Some(file[..file.len() - 10].to_owned()) } else if lower.ends_with(".onnx") { Some(file[..file.len() - 5].to_owned()) } else { None }
}

/// Removes the voice files that are not configured any more; returns the removed file names.
fn prune_in(models: &Path, configured: &[(String, Vec<String>)]) -> Vec<String> {
    let Ok(files) = std::fs::read_dir(models) else { return Vec::new() };
    let keep: Vec<String> = configured.iter().flat_map(|(_, voices)| voices.iter().map(|voice| strip_onnx(voice.rsplit('/').next().unwrap_or(voice)))).filter(|voice| !voice.is_empty()).collect();
    let mut removed = Vec::new();
    for file in files.flatten() {
        let name = file.file_name().to_string_lossy().into_owned();
        let Some(model) = model_name(&name) else { continue };
        if keep.contains(&model) { continue; }
        if std::fs::remove_file(file.path()).is_ok() { log::notice(&format!("removed unused TTS model file: {name}")); removed.push(name); }
    }
    removed
}

pub async fn prune_unconfigured_voices() {
    if !prune_in(&models_directory(), &configured_voices(&tts_settings())).is_empty() { emit_storage_update(); }
}

/// TS `syncConfiguredVoices`.
pub async fn sync_configured_voices() {
    if !js::truthy(&tts_settings()["enabled"]) || !is_installed() { return; }
    prune_unconfigured_voices().await;
    download_voices(None).await;
}

// --- the voice list ---------------------------------------------------------------------------------------------

/// Orders like `localeCompare` for voice names: `_` before `-` before digits before letters, case-insensitive.
fn collation_key(name: &str) -> Vec<(u8, char)> {
    name.chars().map(|c| { let lower = c.to_ascii_lowercase(); (match c { '_' => 0, '-' => 1, c if c.is_ascii_digit() => 2, _ => 3 }, lower) }).collect()
}

/// Locale -> voices from the names of the `.onnx` files (`en_US-lessac-medium.onnx` -> `en_US`).
fn group_voices(paths: &[String]) -> Map<String, Value> {
    let mut grouped: Vec<(String, Vec<String>)> = Vec::new();
    for path in paths {
        let file = path.rsplit('/').next().unwrap_or(path);
        if !file.to_lowercase().ends_with(".onnx") { continue; }
        let name = &file[..file.len() - 5];
        let locale = name.split('-').next().unwrap_or(name).to_owned();
        match grouped.iter_mut().find(|(known, _)| *known == locale) { Some((_, list)) => list.push(name.to_owned()), None => grouped.push((locale, vec![name.to_owned()])) }
    }
    grouped.into_iter().map(|(locale, mut names)| { names.sort_by_key(|name| collation_key(name)); (locale, json!(names)) }).collect()
}

pub fn voices() -> Value { Value::Object(VOICES.lock().unwrap_or_else(|e| e.into_inner()).clone()) }

/// TS `fetchVoices`: every voice of the repository, announced as `notify_voice_list_update`.
pub async fn fetch_voices() {
    let mut paths = Vec::new();
    let mut tree = Tree::new();
    while let Some(entries) = tree.page().await { paths.extend(entries.into_iter().filter(|entry| entry.is_file).map(|entry| entry.path)); }
    *VOICES.lock().unwrap_or_else(|e| e.into_inner()) = group_voices(&paths);
    registry::notify("notify_voice_list_update", json!({"voices": voices()}));
}

// --- install and purge ------------------------------------------------------------------------------------------

/// TS `installTts`: runs the bundled installer (the voices stay).
pub async fn install(force: bool) -> Result<(), String> {
    let _guard = INSTALL.lock().await;
    if !force && is_installed() { return Ok(()); }
    let script = crate::update::install_script("install_tts.sh")?;
    log::notice(&format!("install TTS from {}", script.display()));
    let on_line: runner::LineCallback = Arc::new(|line, _| log::notice(&format!("tts install: {line}")));
    runner::run_streaming("bash", &[&script.to_string_lossy()], None, &[], on_line).await.map_err(|error| format!("TTS installer failed: {error}"))?;
    if !is_installed() { return Err("TTS installer finished but piper is missing".into()); }
    log::success("TTS installation is ready");
    emit_storage_update();
    Ok(())
}

/// TS `purgeTts`: everything including the voices.
pub async fn purge() {
    let _guard = INSTALL.lock().await;
    let root = root();
    if !root.exists() { return; }
    match std::fs::remove_dir_all(&root) { Ok(()) => { log::success(&format!("TTS purged from {}", root.display())); emit_storage_update(); } Err(error) => log::warn(&format!("TTS purge failed: {error}")) }
}

/// TS `applyTtsSettingsChange`: only the enabled toggle installs/purges; changed voices are hot-applied.
async fn apply_settings_change(previous: Value, next: Value) {
    if previous == next { return; }
    let enabled = |tts: &Value| js::truthy(&tts["enabled"]);
    if enabled(&previous) != enabled(&next) {
        if enabled(&next) {
            match install(false).await { Ok(()) => sync_configured_voices().await, Err(error) => log::warn(&format!("failed to apply TTS settings: {error}")) }
        } else { purge().await; }
        return;
    }
    if enabled(&next) && previous["voices"] != next["voices"] { sync_configured_voices().await; }
}

// --- speaking -----------------------------------------------------------------------------------------------------

/// What a speech runs: Piper reading the text from stdin, its raw audio piped into the player.
#[derive(Debug, PartialEq)]
struct Plan { piper: PathBuf, piper_args: Vec<String>, player: String, player_args: Vec<String> }

/// Why nothing is spoken: `(message, is_notice)`.
type Skip = (String, bool);

/// What this machine speaks with; `models` is the models folder.
struct Engine<'a> { models: &'a Path, piper: &'a Path, sink: &'a str, cuda: bool }

/// The checks of TS `speak` in their order.
fn plan(tts: &Value, audio_tts: &Value, locale: &str, requested_voice: &str, engine: &Engine) -> Result<Plan, Skip> {
    let Engine { models, piper, sink, cuda } = *engine;
    if !js::truthy(&tts["enabled"]) { return Err(("TTS skipped: TTS is disabled".into(), true)); }
    if audio_tts.is_null() { return Err(("TTS failed: missing tts audio config".into(), false)); }
    if js::truthy(&audio_tts["muted"]) { return Err(("TTS skipped: muted".into(), true)); }
    let locale = locale.trim();
    if locale.is_empty() { return Err(("TTS failed: locale is required".into(), false)); }
    let configured = configured_voices(tts);
    let voices = configured.iter().find(|(configured_locale, _)| configured_locale == locale).map(|(_, voices)| voices.clone()).unwrap_or_default();
    if voices.is_empty() { return Err((format!("TTS failed: no voice configured for locale '{locale}'"), false)); }
    let explicit = strip_onnx(requested_voice);
    let voice = if explicit.is_empty() { voices[0].clone() } else { explicit };
    if !voices.contains(&voice) { return Err((format!("TTS failed: voice '{voice}' is not configured for locale '{locale}'"), false)); }
    if !piper.exists() { return Err(("TTS failed: Piper is not installed".into(), false)); }
    let model = models.join(format!("{}.onnx", voice.rsplit('/').next().unwrap_or(&voice)));
    if !model.exists() { return Err((format!("TTS failed: voice '{voice}' for locale '{locale}' is not downloaded"), false)); }

    let mut piper_args = Vec::new();
    if cuda { piper_args.push("--cuda".to_owned()); }
    piper_args.extend(["--model".to_owned(), model.to_string_lossy().into_owned(), "--output-raw".to_owned()]);
    log::debug(&format!("TTS locale={locale} voice={voice} sample_rate={}", model_sample_rate(&model)));
    // TS DEFAULT_PLAY_COMMAND, without a shell: the sink name needs no quoting.
    let player_args = ["--raw", "--rate", &model_sample_rate(&model).to_string(), "--channels", "1", "--format", "s16", "--target", sink, "-"].iter().map(|arg| (*arg).to_owned()).collect();
    Ok(Plan { piper: piper.to_path_buf(), piper_args, player: "pw-play".into(), player_args })
}

async fn should_use_cuda() -> bool {
    if matches!(std::env::var("PIPER_AUTO_CUDA").unwrap_or_default().trim().to_lowercase().as_str(), "0" | "false" | "off" | "no") { return false; }
    if Path::new("/dev/nvidiactl").exists() || Path::new("/dev/nvidia0").exists() { return true; }
    tokio::process::Command::new("nvidia-smi").arg("-L").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().await.is_ok_and(|status| status.success())
}

/// Runs a plan; the speech ends when the player does, or at once when `stop` is notified.
async fn run_plan(plan: &Plan, message: &str, stop: Arc<Notify>) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;
    let mut piper = tokio::process::Command::new(&plan.piper).args(&plan.piper_args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true).spawn().map_err(|error| format!("{}: {error}", plan.piper.display()))?;
    let audio: Stdio = piper.stdout.take().ok_or("piper has no output")?.try_into().map_err(|error: std::io::Error| error.to_string())?;
    let mut player = match tokio::process::Command::new(&plan.player).args(&plan.player_args).stdin(audio).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true).spawn() {
        Ok(player) => player,
        Err(error) => { let _ = piper.kill().await; return Err(format!("{}: {error}", plan.player)); }
    };
    let mut input = piper.stdin.take().ok_or("piper has no input")?;
    let text = message.as_bytes().to_vec();
    let write = tokio::spawn(async move { let _ = input.write_all(&text).await; });

    let outcome = tokio::select! {
        _ = stop.notified() => { let _ = piper.kill().await; let _ = player.kill().await; None }
        waited = async { let (piper_status, player_status) = tokio::join!(piper.wait(), player.wait()); (piper_status, player_status) } => Some(waited),
    };
    write.abort();
    match outcome {
        None => Ok(()),
        Some((piper_status, player_status)) => {
            let piper_status = piper_status.map_err(|error| error.to_string())?;
            let player_status = player_status.map_err(|error| error.to_string())?;
            // `pipefail`: either failing fails the speech.
            if !piper_status.success() { return Err(format!("piper exited with {piper_status}")); }
            if !player_status.success() { return Err(format!("{} exited with {player_status}", plan.player)); }
            Ok(())
        }
    }
}

/// TS `speak`: problems are logged, never raised.
pub async fn speak(message: &str, event_uuid: Option<&str>, locale: &str, voice: &str) {
    let tts = tts_settings();
    let audio_tts = audio::data().get("tts").cloned().unwrap_or(Value::Null);
    let cuda = js::truthy(&tts["enabled"]) && should_use_cuda().await;
    let sink = audio::pulse::streambot_sink_name("tts");
    let plan = match plan(&tts, &audio_tts, locale, voice, &Engine { models: &models_directory(), piper: &piper_binary(), sink: &sink, cuda }) {
        Ok(plan) => plan,
        Err((message, notice)) => { if notice { log::notice(&message) } else { log::warn(&message) } return; }
    };
    let stop = Arc::new(Notify::new());
    if let Some(uuid) = event_uuid.filter(|uuid| !uuid.is_empty()) { ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).insert(uuid.to_owned(), stop.clone()); }
    let result = run_plan(&plan, message, stop).await;
    if let Some(uuid) = event_uuid.filter(|uuid| !uuid.is_empty()) { ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).remove(uuid); }
    if let Err(error) = result { log::warn(&format!("TTS failed: {error}")); }
}

/// TS `interruptSpeechByEventUuid`.
pub fn interrupt_by_event_uuid(event_uuid: &str) {
    if event_uuid.is_empty() { return; }
    if let Some(stop) = ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).remove(event_uuid) { stop.notify_one(); }
}

/// `function: speak` of the macros.
fn speak_function<'a>(data: Value, variables: &'a Variables) -> TaskFuture<'a> {
    Box::pin(async move {
        let context = { let mut all = variables.snapshot(); all.insert("variables".into(), variables.to_value()); Value::Object(all) };
        let text = |key: &str| data.get(key).filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default();
        let content = template::fill(&text("content"), &context);
        let event_uuid = data.get("event_uuid").filter(|v| !v.is_null()).map(js::to_string).or_else(|| variables.get("eventUuid").filter(|v| !v.is_null()).map(|v| js::to_string(&v)));
        speak(&content, event_uuid.as_deref(), &text("locale"), &text("voice")).await;
        Ok(())
    })
}

/// Startup: the (empty) voice list for clients, the function, the settings hook and the hourly refresh.
pub fn init() {
    registry::notify("notify_voice_list_update", json!({"voices": voices()}));
    macros::tasks::register_function("speak", speak_function);
    settings::subscribe(|previous, next| {
        let (previous, next) = (previous["tts"].clone(), next["tts"].clone());
        if previous != next { runtime::spawn(apply_settings_change(previous, next)); }
    });
    runtime::spawn(async { loop { tokio::time::sleep(VOICE_REFRESH).await; fetch_voices().await; } });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_voices_are_cleaned_up() {
        let tts = json!({"voices": {"en_US": ["a.onnx", " b ", "a", ""], "de_DE": "c", " ": ["x"], "fr_FR": [], "xx": [null]}});
        assert_eq!(configured_voices(&tts), vec![("en_US".to_owned(), vec!["a".to_owned(), "b".to_owned()]), ("de_DE".to_owned(), vec!["c".to_owned()])]);
        assert!(configured_voices(&json!({"voices": []})).is_empty());
    }

    #[test]
    fn the_link_header_gives_the_next_page() {
        let header = r#"<https://h/api?cursor=1>; rel="next", <https://h/api>; rel="first""#;
        assert_eq!(next_link(header).as_deref(), Some("https://h/api?cursor=1"));
        assert_eq!(next_link(r#"<https://h/api>; rel="first""#), None);
        assert_eq!(next_link("<https://h/x>; rel=next").as_deref(), Some("https://h/x"));
    }

    #[test]
    fn voice_queries_match_by_name_or_path() {
        let entry = |path: &str| Entry { path: path.into(), is_file: true };
        let (mut onnx, mut json) = (None, None);
        let by_name = Query::new("en_US-lessac-medium");
        assert!(!by_name.feed(&entry("en/en_US/lessac/medium/en_US-lessac-medium.onnx"), &mut onnx, &mut json));
        assert!(by_name.feed(&entry("en/en_US/lessac/medium/en_US-lessac-medium.onnx.json"), &mut onnx, &mut json));
        assert_eq!((onnx.as_deref(), json.as_deref()), (Some("en/en_US/lessac/medium/en_US-lessac-medium.onnx"), Some("en/en_US/lessac/medium/en_US-lessac-medium.onnx.json")));

        let (mut onnx, mut json) = (None, None);
        let by_path = Query::new("/de/de_DE/eva_k/x_low/de_DE-eva_k-x_low");
        assert_eq!(by_path.explicit.as_deref(), Some("de/de_DE/eva_k/x_low/de_DE-eva_k-x_low.onnx"));
        by_path.feed(&Entry { path: "de/de_DE/eva_k".into(), is_file: false }, &mut onnx, &mut json);
        by_path.feed(&entry("other/de_DE-eva_k-x_low.onnx"), &mut onnx, &mut json);
        assert_eq!(onnx, None, "a path query ignores the same name elsewhere");
    }

    #[test]
    fn voices_are_grouped_by_locale_and_sorted() {
        let paths: Vec<String> = ["en/en_US/b/medium/en_US-b-medium.onnx", "en/en_US/b/medium/en_US-b-medium.onnx.json", "en/en_US/a/low/en_US-a_x-low.onnx", "en/en_US/a/low/en_US-a-low.onnx", "de/de_DE/z/low/de_DE-z-low.onnx", "README.md"].iter().map(|path| (*path).to_owned()).collect();
        assert_eq!(Value::Object(group_voices(&paths)), json!({"en_US": ["en_US-a_x-low", "en_US-a-low", "en_US-b-medium"], "de_DE": ["de_DE-z-low"]}));
    }

    #[test]
    fn unused_models_are_pruned_with_their_config() {
        let dir = std::env::temp_dir().join(format!("streambot-tts-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        for file in ["keep.onnx", "keep.onnx.json", "drop.onnx", "drop.onnx.json", "notes.txt"] { std::fs::write(dir.join(file), "x").unwrap(); }
        let mut removed = prune_in(&dir, &[("en".to_owned(), vec!["voices/keep".to_owned()])]);
        removed.sort();
        assert_eq!(removed, vec!["drop.onnx", "drop.onnx.json"]);
        assert!(dir.join("keep.onnx").exists() && dir.join("notes.txt").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_speech_needs_everything_in_order() {
        let dir = std::env::temp_dir().join(format!("streambot-tts-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let piper = dir.join("piper");
        let tts = json!({"enabled": true, "voices": {"en_US": ["v1", "v2"]}});
        let audio = json!({"muted": false});
        let try_plan = |tts: &Value, audio: &Value, locale: &str, voice: &str| plan(tts, audio, locale, voice, &Engine { models: &dir, piper: &piper, sink: "streambot_tts", cuda: false });
        let message = |result: Result<Plan, Skip>| result.unwrap_err().0;

        assert_eq!(message(try_plan(&json!({"enabled": false}), &audio, "en_US", "")), "TTS skipped: TTS is disabled");
        assert_eq!(message(try_plan(&tts, &Value::Null, "en_US", "")), "TTS failed: missing tts audio config");
        assert_eq!(message(try_plan(&tts, &json!({"muted": true}), "en_US", "")), "TTS skipped: muted");
        assert_eq!(message(try_plan(&tts, &audio, " ", "")), "TTS failed: locale is required");
        assert_eq!(message(try_plan(&tts, &audio, "fr_FR", "")), "TTS failed: no voice configured for locale 'fr_FR'");
        assert_eq!(message(try_plan(&tts, &audio, "en_US", "other.onnx")), "TTS failed: voice 'other' is not configured for locale 'en_US'");
        assert_eq!(message(try_plan(&tts, &audio, "en_US", "")), "TTS failed: Piper is not installed");
        std::fs::write(&piper, "").unwrap();
        assert_eq!(message(try_plan(&tts, &audio, "en_US", "")), "TTS failed: voice 'v1' for locale 'en_US' is not downloaded");

        std::fs::write(dir.join("v2.onnx"), "").unwrap();
        std::fs::write(dir.join("v2.onnx.json"), r#"{"audio": {"sample_rate": 16000}}"#).unwrap();
        let planned = try_plan(&tts, &audio, "en_US", "v2.onnx").unwrap();
        assert_eq!(planned.piper_args, vec!["--model".to_owned(), dir.join("v2.onnx").to_string_lossy().into_owned(), "--output-raw".to_owned()]);
        assert_eq!(planned.player_args.join(" "), "--raw --rate 16000 --channels 1 --format s16 --target streambot_tts -");
        assert_eq!(plan(&tts, &audio, "en_US", "v2", &Engine { models: &dir, piper: &piper, sink: "s", cuda: true }).unwrap().piper_args[0], "--cuda");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_sample_rate_comes_from_the_model_config() {
        let dir = std::env::temp_dir().join(format!("streambot-tts-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let model = dir.join("m.onnx");
        assert_eq!(model_sample_rate(&model), 22050);
        std::fs::write(dir.join("m.onnx.json"), r#"{"audio": {"sample_rate": 44100.4}}"#).unwrap();
        assert_eq!(model_sample_rate(&model), 44100);
        std::fs::write(dir.join("m.onnx.json"), r#"{"audio": {}}"#).unwrap();
        assert_eq!(model_sample_rate(&model), 22050);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The pipeline with harmless programs: `cat` as the voice, a shell writing the audio to a file as the player.
    #[tokio::test]
    async fn the_text_reaches_the_player_and_an_interrupt_ends_the_speech() {
        let dir = std::env::temp_dir().join(format!("streambot-tts-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("audio.raw");
        let plan = Plan { piper: PathBuf::from("cat"), piper_args: vec![], player: "sh".into(), player_args: vec!["-c".into(), format!("cat > {}", out.display())] };
        run_plan(&plan, "hello ünïcode", Arc::new(Notify::new())).await.unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "hello ünïcode");

        let failing = Plan { piper: PathBuf::from("false"), piper_args: vec![], player: "cat".into(), player_args: vec![] };
        assert!(run_plan(&failing, "x", Arc::new(Notify::new())).await.unwrap_err().contains("piper exited"));
        assert!(run_plan(&Plan { piper: PathBuf::from("/nonexistent/piper"), ..failing }, "x", Arc::new(Notify::new())).await.is_err());

        let slow = Plan { piper: PathBuf::from("sleep"), piper_args: vec!["30".into()], player: "cat".into(), player_args: vec![] };
        let stop = Arc::new(Notify::new());
        ACTIVE.lock().unwrap().insert("uuid-1".into(), stop.clone());
        let started = std::time::Instant::now();
        let run = tokio::spawn(async move { run_plan(&slow, "x", stop).await });
        tokio::time::sleep(Duration::from_millis(200)).await;
        interrupt_by_event_uuid("uuid-1");
        run.await.unwrap().unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!ACTIVE.lock().unwrap().contains_key("uuid-1"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
