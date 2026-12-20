//! The audio interfaces (alert, tts, music, ...) with their volumes, outputs and presets (TS
//! AudioHelper). State lives in `streambot-audio.json` / `streambot-audio-presets.json` next to
//! the settings; the sound server is only reached through `pulse` (pactl) and `sink`.
pub mod api;
pub mod pulse;
pub mod sink;
pub mod virtual_cable;

pub use sink::sync_cable_routing;

use crate::{config::file::config_root, internal::log, macros::js, server::registry};
use serde_json::{json, Map, Value};
use std::{collections::HashMap, path::PathBuf, sync::{LazyLock, Mutex, MutexGuard}, time::{Duration, Instant}};

const OUTPUTS_REFRESH_INTERVAL: Duration = Duration::from_millis(2000);

#[derive(Default)]
pub(crate) struct Audio {
    /// `audioData`: interface -> state (volume, muted, linked outputs, config values).
    pub data: Map<String, Value>,
    pub presets: Map<String, Value>,
    pub outputs: Vec<Value>,
    outputs_refreshed: Option<Instant>,
    /// Volume writes in flight: the readback of the sound server must not overwrite them.
    write_generation: HashMap<String, u64>,
    write_pending: HashMap<String, u64>,
}

static AUDIO: LazyLock<Mutex<Audio>> = LazyLock::new(|| Mutex::new(Audio::default()));

pub(crate) fn audio() -> MutexGuard<'static, Audio> { AUDIO.lock().unwrap_or_else(|e| e.into_inner()) }

/// `audioData` for the panels and the other helpers.
pub fn data() -> Value { Value::Object(audio().data.clone()) }
pub fn outputs() -> Value { Value::Array(audio().outputs.clone()) }
pub fn presets() -> Value { Value::Object(audio().presets.clone()) }

/// Where the state files live; tests point it at a temp folder.
#[cfg(not(test))]
fn root() -> PathBuf { config_root() }
#[cfg(test)]
static TEST_ROOT: Mutex<Option<PathBuf>> = Mutex::new(None);
#[cfg(test)]
fn root() -> PathBuf { TEST_ROOT.lock().unwrap().clone().expect("audio tests must set a temp root before touching files") }

fn volume_path() -> PathBuf { root().join("streambot-audio.json") }
fn presets_path() -> PathBuf { root().join("streambot-audio-presets.json") }

// --- values --------------------------------------------------------------------------------------

/// `Number(a ?? b ?? ... ?? default)`.
fn number_of(values: &[Option<&Value>], default: f64) -> f64 {
    values.iter().flatten().find(|value| !value.is_null()).map_or(default, |value| js::to_number(value))
}

/// TS `normalizeVolume`: clamped to 0..1, 0 when it is not a number.
pub fn normalize_volume(volume: f64) -> f64 { if volume.is_finite() { volume.clamp(0.0, 1.0) } else { 0.0 } }

pub fn volumes_equal(left: f64, right: f64) -> bool { (left - right).abs() < 0.000001 }

/// JS `Number(x.toFixed(6))`.
fn round6(value: f64) -> f64 { (value * 1_000_000.0).round() / 1_000_000.0 }

/// TS `isEnabled`.
pub fn is_enabled(value: &Value) -> bool { *value == json!(true) || *value == json!("true") }

/// TS `normalizeLinkedOutputs`: unique, trimmed, non-empty names.
pub fn normalize_linked_outputs(value: &Value) -> Vec<String> {
    match value {
        Value::Array(list) => {
            let mut result: Vec<String> = Vec::new();
            for item in list {
                let name = js::to_string(item).trim().to_owned();
                if !name.is_empty() && !result.contains(&name) { result.push(name); }
            }
            result
        }
        Value::String(text) if !text.trim().is_empty() => vec![text.trim().to_owned()],
        _ => Vec::new(),
    }
}

/// TS `normalizeLinkVolumes`.
pub fn normalize_link_volumes(value: &Value) -> Map<String, Value> {
    let mut result = Map::new();
    if let Value::Object(map) = value {
        for (output, volume) in map {
            let parsed = js::to_number(volume);
            if !output.is_empty() && parsed.is_finite() { result.insert(output.clone(), js::number(normalize_volume(parsed))); }
        }
    }
    result
}

fn linked_outputs_of(state: &Value) -> Vec<String> {
    normalize_linked_outputs(if state["linked_outputs"].is_null() { &state["linked_output"] } else { &state["linked_outputs"] })
}

/// TS `normalizeVolumeForInterface`: within the configured range and snapped to its step.
pub fn normalize_volume_for(data: &Map<String, Value>, interface: &str, volume: f64) -> f64 {
    let state = data.get(interface).unwrap_or(&Value::Null);
    let number = |key: &str, default: f64| { let value = js::to_number(state.get(key).filter(|v| !v.is_null()).unwrap_or(&json!(default))); value };
    let (min, max, step) = (number("min_range", 0.0), number("max_range", 1.0), number("steps_range", 0.01));
    let safe_min = if min.is_finite() { min } else { 0.0 };
    let safe_max = if max.is_finite() { max } else { 1.0 };
    let clamped = normalize_volume(volume).clamp(safe_min, safe_max.max(safe_min));
    if !step.is_finite() || step <= 0.0 { return clamped; }
    let stepped = safe_min + ((clamped - safe_min) / step).round() * step;
    // No floating point artifacts such as 0.7500000000000001.
    round6(stepped).clamp(safe_min, safe_max.max(safe_min))
}

fn channel_volume(state: &Value) -> f64 { normalize_volume(number_of(&[state.get("current_volume"), state.get("default_volume")], 0.2)) }

pub fn is_per_link_control(data: &Map<String, Value>, interface: &str) -> bool { data.get(interface).is_some_and(|state| state["per_link_control"] == json!(true)) }

/// TS `getEffectiveInterfaceVolume`: what the loopbacks play at (0 while muted).
pub fn effective_interface_volume(data: &Map<String, Value>, interface: &str) -> f64 {
    match data.get(interface) {
        Some(state) if state["muted"] != json!(true) => channel_volume(state),
        _ => 0.0,
    }
}

/// TS `getLinkVolume`: one link (interface -> output) ignoring mute.
pub fn link_volume(data: &Map<String, Value>, interface: &str, output: Option<&str>) -> f64 {
    let Some(state) = data.get(interface) else { return 0.0 };
    let channel = channel_volume(state);
    let Some(output) = output.filter(|_| is_per_link_control(data, interface)) else { return channel };
    let link = state["link_volumes"].get(output).map_or(f64::NAN, js::to_number);
    if link.is_finite() { normalize_volume(link) } else { channel }
}

pub fn effective_link_volume(data: &Map<String, Value>, interface: &str, output: Option<&str>) -> f64 {
    match data.get(interface) { Some(state) if state["muted"] != json!(true) => link_volume(data, interface, output), _ => 0.0 }
}

/// TS `ensureLinkVolumes`: every linked output gets a link volume (the interface volume by default).
pub fn ensure_link_volumes(data: &mut Map<String, Value>, interface: &str) {
    let Some(state) = data.get_mut(interface) else { return };
    let mut volumes = normalize_link_volumes(&state["link_volumes"]);
    let channel = channel_volume(state);
    for output in linked_outputs_of(state) { volumes.entry(output).or_insert_with(|| js::number(channel)); }
    state["link_volumes"] = Value::Object(volumes);
}

/// TS `applyAudioVolumeState`: the in-memory state for a volume (0 = muted, the volume is kept).
pub fn apply_volume_state(data: &mut Map<String, Value>, interface: &str, volume: f64) {
    let Some(state) = data.get_mut(interface) else { return };
    let safe = normalize_volume(volume);
    let was_muted = state["muted"] == json!(true);
    let previous = number_of(&[state.get("current_volume")], 0.0);
    if safe == 0.0 {
        if !was_muted { log::regular(&format!("mute {interface}")); }
        state["muted"] = json!(true);
        // The last useful volume stays while muted, so unmute can restore it.
        if !previous.is_finite() { state["current_volume"] = js::number(number_of(&[state.get("min_range")], 0.0)); }
    } else {
        if was_muted || !volumes_equal(previous, safe) { log::regular(&format!("set volume for {interface} to {safe}")); }
        state["current_volume"] = js::number(safe);
        state["muted"] = json!(false);
    }
}

// --- config --------------------------------------------------------------------------------------

fn default_config() -> Map<String, Value> {
    let entry = |volume: f64| json!({"default_volume": volume, "min_range": 0, "max_range": 1, "steps_range": 0.01, "pipewire_sink": true});
    [("alert", entry(0.8)), ("tts", entry(0.12)), ("music", entry(0.25))].into_iter().map(|(name, value)| (name.to_owned(), value)).collect()
}

/// js-conf-parser `parseValue`: numbers, booleans and `{...}` objects are typed.
fn parse_config_value(raw: &str) -> Value {
    let raw = raw.trim();
    if raw.is_empty() { return Value::Null; }
    let number = js::to_number(&Value::String(raw.to_owned()));
    if !number.is_nan() { return js::number(number); }
    match raw { "true" => return json!(true), "false" => return json!(false), _ => {} }
    if raw.starts_with('{') && raw.contains('}') { if let Ok(value) = serde_json::from_str(raw) { return value; } }
    Value::String(raw.replace('\'', ""))
}

/// TS `getAudioConfigWithDefaults`: the `[audio <name>]` sections over the defaults.
fn config_with_defaults() -> Map<String, Value> {
    let mut merged = Map::new();
    let configured: Vec<(String, Map<String, Value>)> = crate::config::try_get().map(|config| config.sections_with_prefix("audio")
        .map(|(name, values)| (name.to_owned(), values.iter().map(|(key, value)| (key.clone(), parse_config_value(value))).collect())).collect()).unwrap_or_default();
    for (name, mut base) in default_config().into_iter().map(|(name, value)| (name, value.as_object().cloned().unwrap_or_default())) {
        if let Some((_, extra)) = configured.iter().find(|(key, _)| *key == name) { base.extend(extra.clone()); }
        merged.insert(name, Value::Object(base));
    }
    for (name, values) in configured { merged.entry(name).or_insert(Value::Object(values)); }
    merged
}

// --- files ---------------------------------------------------------------------------------------

pub(crate) fn pretty(value: &Value) -> String {
    let mut bytes = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b"    ");
    match serde::Serialize::serialize(value, &mut serde_json::Serializer::with_formatter(&mut bytes, formatter)) {
        Ok(()) => String::from_utf8(bytes).unwrap_or_default(),
        Err(_) => value.to_string(),
    }
}

fn read_json(path: &std::path::Path, what: &str) -> Value {
    let Ok(text) = std::fs::read_to_string(path) else { return json!({}) };
    match serde_json::from_str::<Value>(&text) {
        Ok(value) => value,
        Err(error) => { log::warn(&format!("loading {what} failed:")); log::warn(&error.to_string()); json!({}) }
    }
}

fn write_json(path: &std::path::Path, value: &Value, what: &str) {
    if let Some(parent) = path.parent() { let _ = std::fs::create_dir_all(parent); }
    if let Err(error) = std::fs::write(path, pretty(value)) { log::warn(&format!("saving {what} failed:")); log::warn(&error.to_string()); }
}

/// TS `saveAudioVolumes`.
pub fn save_volumes() {
    let saved: Map<String, Value> = audio().data.iter().map(|(key, state)| {
        let mut entry = json!({
            "current_volume": state["current_volume"], "muted": state["muted"] == json!(true),
            "per_link_control": state["per_link_control"] == json!(true), "link_volumes": normalize_link_volumes(&state["link_volumes"]),
        });
        if is_enabled(&state["pipewire_sink"]) {
            let linked = linked_outputs_of(state);
            entry["linked_output"] = linked.first().map_or(Value::Null, |first| json!(first));
            entry["linked_outputs"] = json!(linked);
        }
        (key.clone(), entry)
    }).collect();
    write_json(&volume_path(), &Value::Object(saved), "audio volumes");
}

fn save_presets() { let presets = Value::Object(audio().presets.clone()); write_json(&presets_path(), &presets, "audio presets"); }

// --- notifies ------------------------------------------------------------------------------------

pub fn notify_update() { registry::notify("notify_audio_update", data()); }
pub fn notify_outputs() { registry::notify("notify_audio_outputs_update", outputs()); }
pub fn notify_presets() { registry::notify("notify_audio_presets_update", json!({"presets": presets()})); }

/// TS `triggerAudioEvent`: the configured event gets the audio state next to its payload.
async fn trigger_event(name: &str, payload: Value) {
    let mut variables = payload.as_object().cloned().unwrap_or_default();
    variables.insert("audio".into(), data());
    variables.insert("audio_outputs".into(), outputs());
    crate::twitch::events::trigger_configured_event(name, variables, None).await;
}

// --- volume writes -------------------------------------------------------------------------------

/// Marks a volume write as in flight (TS `withVolumeWrite`), so the readback cannot overwrite the state.
pub(crate) fn begin_write(interface: &str) -> u64 {
    let mut audio = audio();
    let generation = audio.write_generation.get(interface).copied().unwrap_or(0) + 1;
    audio.write_generation.insert(interface.to_owned(), generation);
    audio.write_pending.insert(interface.to_owned(), generation);
    generation
}

pub(crate) fn end_write(interface: &str, generation: u64) {
    let mut audio = audio();
    if audio.write_pending.get(interface) == Some(&generation) { audio.write_pending.remove(interface); }
}

pub(crate) fn write_pending(interface: &str) -> bool { audio().write_pending.contains_key(interface) }

/// TS `setVolume`.
pub async fn set_volume(interface: &str, volume: f64, send_update: bool, save: bool) {
    let (previous_volume, previous_muted, safe, generation, pipewire, command) = {
        let mut guard = audio();
        let audio = &mut *guard;
        let Some(state) = audio.data.get(interface) else { return };
        let previous_volume = number_of(&[state.get("current_volume")], 0.0);
        let previous_muted = state["muted"] == json!(true);
        let safe = normalize_volume_for(&audio.data, interface, volume);
        let generation = audio.write_generation.get(interface).copied().unwrap_or(0) + 1;
        audio.write_generation.insert(interface.to_owned(), generation);
        audio.write_pending.insert(interface.to_owned(), generation);

        // With per-link control a channel volume write sets every link to that volume. Unmuting
        // (restoring the retained volume) keeps the individual link volumes.
        if is_per_link_control(&audio.data, interface) && safe > 0.0 {
            let unmute = previous_muted && volumes_equal(safe, previous_volume);
            if !unmute {
                ensure_link_volumes(&mut audio.data, interface);
                if let Some(links) = audio.data.get_mut(interface).and_then(|state| state["link_volumes"].as_object_mut()) {
                    for volume in links.values_mut() { *volume = js::number(safe); }
                }
            }
        }
        apply_volume_state(&mut audio.data, interface, safe);
        let state = &audio.data[interface];
        let command = if js::truthy(&state["command"]) { js::to_string(&state["command"]) } else { String::new() };
        (previous_volume, previous_muted, safe, generation, is_enabled(&state["pipewire_sink"]), command)
    };

    if save { save_volumes(); }
    if send_update { notify_update(); }

    if pipewire {
        sink::set_output_volume(interface, safe).await;
    } else if !command.is_empty() {
        if let Err(error) = execute(&format!("{command} {}", js::to_string(&js::number(safe)))).await {
            log::warn(&format!("setting volume for {interface} failed:"));
            log::warn(&error);
        }
    }
    end_write(interface, generation);

    // A newer slider write happened meanwhile: do not emit events from stale data.
    if audio().write_generation.get(interface) != Some(&generation) || !send_update { return; }

    let next = audio().data.get(interface).cloned();
    let next_volume = next.as_ref().map_or(safe, |state| number_of(&[state.get("current_volume")], safe));
    let next_muted = next.as_ref().is_some_and(|state| state["muted"] == json!(true));
    let payload = json!({
        "audio_interface": interface, "interface": interface, "previous_volume": js::number(previous_volume), "volume": js::number(next_volume),
        "previous_muted": previous_muted, "muted": next_muted, "audio_interface_data": next,
    });
    trigger_event("event_audio_volume", payload.clone()).await;
    if !previous_muted && next_muted { trigger_event("event_audio_mute", payload).await; }
    else if previous_muted && !next_muted { trigger_event("event_audio_unmute", payload).await; }
}

async fn execute(command: &str) -> Result<(), String> {
    let output = tokio::process::Command::new("sh").arg("-c").arg(command).stdin(std::process::Stdio::null()).output().await.map_err(|error| error.to_string())?;
    if output.status.success() { Ok(()) } else { Err(format!("Command failed: {command}\n{}", String::from_utf8_lossy(&output.stderr))) }
}

/// TS `setAudioLinkVolume`.
pub async fn set_link_volume(interface: &str, output: &str, volume: f64) -> Value {
    let (safe, previous) = {
        let mut guard = audio();
        let audio = &mut *guard;
        let Some(state) = audio.data.get(interface) else { return json!({"error": "unknown interface"}) };
        if !is_enabled(&state["pipewire_sink"]) { return json!({"error": "interface is not a pipewire sink"}); }
        if output.is_empty() { return json!({"error": "missing output"}); }
        if !linked_outputs_of(state).iter().any(|linked| linked == output) { return json!({"error": "output is not linked"}); }
        let safe = normalize_volume_for(&audio.data, interface, volume);
        let previous = link_volume(&audio.data, interface, Some(output));
        audio.data.get_mut(interface).map(|state| state["per_link_control"] = json!(true));
        ensure_link_volumes(&mut audio.data, interface);
        audio.data.get_mut(interface).map(|state| state["link_volumes"][output] = js::number(safe));
        (safe, previous)
    };
    save_volumes();
    notify_update();
    write_interface_volume(interface).await;
    let state = audio().data.get(interface).cloned();
    trigger_event("event_audio_link_volume", json!({
        "audio_interface": interface, "interface": interface, "output": output, "previous_volume": js::number(previous), "volume": js::number(safe), "audio_interface_data": state,
    })).await;
    json!({"interface": interface, "output": output, "volume": js::number(safe)})
}

/// TS `setAudioPerLinkControl`.
pub async fn set_per_link_control(interface: &str, enabled: bool) -> Value {
    {
        let mut guard = audio();
        let audio = &mut *guard;
        let Some(state) = audio.data.get_mut(interface) else { return json!({"error": "unknown interface"}) };
        if !is_enabled(&state["pipewire_sink"]) { return json!({"error": "interface is not a pipewire sink"}); }
        state["per_link_control"] = json!(enabled);
        if enabled { ensure_link_volumes(&mut audio.data, interface); }
    }
    save_volumes();
    notify_update();
    write_interface_volume(interface).await;
    json!({"interface": interface, "per_link_control": enabled})
}

/// The effective interface volume onto its loopbacks, as a tracked write.
async fn write_interface_volume(interface: &str) {
    let generation = begin_write(interface);
    let volume = effective_interface_volume(&audio().data, interface);
    sink::set_output_volume(interface, volume).await;
    end_write(interface, generation);
}

// --- outputs -------------------------------------------------------------------------------------

/// TS `getAvailableAudioOutputs`: the sound server's sinks, minus the streambot ones.
pub async fn available_outputs() -> Vec<Value> {
    let mut outputs = Vec::new();
    let result: Result<(), String> = async {
        let default_sink = pulse::default_sink_name().await;
        let short = pulse::run(&["list", "sinks", "short"]).await?;
        let details = pulse::parse_sink_details(&pulse::run(&["list", "sinks"]).await?);
        let sinks = pulse::parse_short_sinks(&short);
        let description_of = |name: &str| details.get(name).and_then(|detail| detail["description"].as_str()).map(str::to_owned);

        let names_by_id: HashMap<String, String> = sinks.iter()
            .filter(|(id, name, ..)| !id.is_empty() && !name.is_empty() && !pulse::is_streambot_sink(name, description_of(name).as_deref()))
            .map(|(id, name, ..)| (id.clone(), name.clone())).collect();
        let links = sink::active_links(&names_by_id).await;
        let cables = virtual_cable::cables();

        for (id, name, driver, format) in sinks {
            if name.is_empty() { continue; }
            let detail = details.get(&name).cloned().unwrap_or(Value::Null);
            if pulse::is_streambot_sink(&name, detail["description"].as_str()) && !virtual_cable::is_sink(&name) { continue; }
            let is_default = default_sink.as_deref() == Some(name.as_str());
            let state = detail["state"].as_str().map(str::to_owned);
            let active = is_default && state.as_deref().unwrap_or_default().to_uppercase() == "RUNNING";
            let cable = cables.iter().find(|cable| virtual_cable::sink_name(&cable.id) == name);
            outputs.push(json!({
                "id": id, "name": name, "description": detail["description"].as_str().unwrap_or(&name), "driver": driver, "format": format, "state": state,
                "volume": detail.get("volume").cloned().unwrap_or(Value::Null), "muted": detail["muted"] == json!(true),
                "is_default": is_default, "default": is_default, "is_active_default": active, "active": active,
                "linked_interfaces": linked_interfaces_for(&name, &links),
                "virtual_audio_cable": cable.is_some(), "virtual_audio_cable_id": cable.map(|cable| cable.id.clone()),
                "virtual_audio_cable_name": cable.map(|cable| cable.name.clone()), "virtual_audio_cable_channels": cable.and_then(|cable| cable.channels.clone()),
            }));
        }
        Ok(())
    }.await;
    if let Err(error) = result { log::warn("loading audio outputs failed:"); log::warn(&error); }
    sort_outputs(outputs)
}

/// TS `getLinkedInterfacesForOutput`.
fn linked_interfaces_for(output: &str, active: &HashMap<String, Vec<String>>) -> Vec<String> {
    audio().data.iter().filter(|(key, state)| {
        linked_outputs_of(state).iter().any(|linked| linked == output) || active.get(*key).is_some_and(|outputs| outputs.iter().any(|linked| linked == output))
    }).map(|(key, _)| key.clone()).collect()
}

/// TS `sortAudioOutputs`: physical outputs first, then the virtual cables in their configured order.
fn sort_outputs(outputs: Vec<Value>) -> Vec<Value> {
    let order: Vec<String> = virtual_cable::cables().into_iter().map(|cable| cable.id).collect();
    let (mut virtual_outputs, physical): (Vec<Value>, Vec<Value>) = outputs.into_iter().partition(|output| output["virtual_audio_cable"] == json!(true));
    virtual_outputs.sort_by_key(|output| order.iter().position(|id| output["virtual_audio_cable_id"].as_str() == Some(id.as_str())).unwrap_or(usize::MAX));
    physical.into_iter().chain(virtual_outputs).collect()
}

/// TS `refreshAudioOutputs`.
pub async fn refresh_outputs(force: bool) {
    {
        let audio = audio();
        if !force && !audio.outputs.is_empty() && audio.outputs_refreshed.is_some_and(|at| at.elapsed() < OUTPUTS_REFRESH_INTERVAL) { return; }
    }
    let outputs = available_outputs().await;
    let mut audio = audio();
    audio.outputs = outputs;
    audio.outputs_refreshed = Some(Instant::now());
}

async fn find_output(name: &str) -> Option<Value> {
    available_outputs().await.into_iter().find(|output| output["name"] == name || output["id"] == name)
}

/// TS `setAudioOutputVolume`.
pub async fn set_output_volume(name: &str, volume: f64) -> Value {
    if name.is_empty() { return json!({"error": "missing output"}); }
    let Some(output) = find_output(name).await else { return json!({"error": "unknown output"}) };
    let safe = normalize_volume(volume);
    let output_name = output["name"].as_str().unwrap_or_default().to_owned();
    if let Err(error) = pulse::set_sink_volume(&output_name, safe).await {
        log::warn(&format!("setting output volume for {output_name} failed:"));
        log::warn(&error);
        return json!({"error": "setting output volume failed"});
    }
    refresh_outputs(true).await;
    notify_outputs();
    let updated = audio().outputs.iter().find(|item| item["name"] == output_name.as_str()).cloned().unwrap_or(output);
    trigger_event("event_audio_output_volume", json!({"output": output_name, "output_data": updated, "volume": js::number(safe)})).await;
    json!({"output": output_name, "volume": js::number(safe)})
}

/// TS `setAudioOutputMute`.
pub async fn set_output_mute(name: &str, muted: bool) -> Value {
    if name.is_empty() { return json!({"error": "missing output"}); }
    let Some(output) = find_output(name).await else { return json!({"error": "unknown output"}) };
    let output_name = output["name"].as_str().unwrap_or_default().to_owned();
    if let Err(error) = pulse::set_sink_mute(&output_name, muted).await {
        log::warn(&format!("setting output mute for {output_name} failed:"));
        log::warn(&error);
        return json!({"error": "setting output mute failed"});
    }
    refresh_outputs(true).await;
    notify_outputs();
    let updated = audio().outputs.iter().find(|item| item["name"] == output_name.as_str()).cloned().unwrap_or(output);
    trigger_event(if muted { "event_audio_output_mute" } else { "event_audio_output_unmute" }, json!({"output": output_name, "output_data": updated, "muted": muted})).await;
    json!({"output": output_name, "muted": muted})
}

static UPDATE_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static UPDATE_PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// TS `sendAudioUpdate`: reads the sound server back and tells the panels. One run at a time;
/// calls that arrive meanwhile cause one more run afterwards.
pub async fn send_update(force_outputs: bool) {
    use std::sync::atomic::Ordering::SeqCst;
    if UPDATE_RUNNING.swap(true, SeqCst) { UPDATE_PENDING.store(true, SeqCst); return; }
    let _ = tokio::join!(sink::refresh_volumes(), refresh_outputs(force_outputs));
    // PORT-LINK(music): updateMusicVolumeFromAudio(audioData) once the music player exists.
    notify_update();
    notify_outputs();
    UPDATE_RUNNING.store(false, SeqCst);
    if UPDATE_PENDING.swap(false, SeqCst) { schedule_update(false); }
}

/// `void sendAudioUpdate()`.
pub fn schedule_update(force_outputs: bool) { crate::internal::runtime::spawn(async move { send_update(force_outputs).await }); }

// --- linking -------------------------------------------------------------------------------------

/// TS `linkPipewireSinkToAudioOutput`.
pub async fn link_output(interface: &str, output_name: &str) -> Value {
    {
        let audio = audio();
        let Some(state) = audio.data.get(interface) else { return json!({"error": "unknown interface"}) };
        if !is_enabled(&state["pipewire_sink"]) { return json!({"error": "interface is not a pipewire sink"}); }
    }
    if output_name.is_empty() { return json!({"error": "missing output"}); }
    let Some(output) = available_outputs().await.into_iter().find(|item| item["name"] == output_name) else { return json!({"error": "unknown output"}) };
    let output_name = output["name"].as_str().unwrap_or_default().to_owned();

    let linked = {
        let mut guard = audio();
        let audio = &mut *guard;
        let Some(state) = audio.data.get_mut(interface) else { return json!({"error": "unknown interface"}) };
        let mut linked = linked_outputs_of(state);
        if !linked.contains(&output_name) { linked.push(output_name.clone()); }
        set_linked(state, &linked);
        if is_per_link_control(&audio.data, interface) { ensure_link_volumes(&mut audio.data, interface); }
        linked
    };
    relink(interface, &linked).await;
    trigger_event("event_audio_output_link", json!({
        "audio_interface": interface, "interface": interface, "output": output_name, "outputs": linked, "audio_interface_data": audio().data.get(interface),
    })).await;
    json!({"linked": true, "interface": interface, "output": output_name, "outputs": linked})
}

/// TS `unlinkPipewireSinkFromAudioOutput`: one output, or all of them without a name.
pub async fn unlink_output(interface: &str, output_name: Option<&str>) -> Value {
    let linked = {
        let mut audio = audio();
        let Some(state) = audio.data.get_mut(interface) else { return json!({"error": "unknown interface"}) };
        if !is_enabled(&state["pipewire_sink"]) { return json!({"error": "interface is not a pipewire sink"}); }
        let mut linked = linked_outputs_of(state);
        match output_name { Some(name) => linked.retain(|output| output != name), None => linked.clear() }
        set_linked(state, &linked);
        linked
    };
    relink(interface, &linked).await;
    trigger_event("event_audio_output_unlink", json!({
        "audio_interface": interface, "interface": interface, "output": output_name, "outputs": linked, "audio_interface_data": audio().data.get(interface),
    })).await;
    json!({"unlinked": true, "interface": interface, "output": output_name, "outputs": linked})
}

fn set_linked(state: &mut Value, linked: &[String]) {
    state["linked_outputs"] = json!(linked);
    state["linked_output"] = linked.first().map_or(Value::Null, |first| json!(first));
}

/// Rebuilds the loopbacks of an interface for its outputs and puts the wanted volume on them.
async fn relink(interface: &str, linked: &[String]) {
    let wanted = effective_interface_volume(&audio().data, interface);
    sink::setup(interface, linked, false).await;
    sink::set_output_volume(interface, wanted).await;
    apply_volume_state(&mut audio().data, interface, wanted);
    save_volumes();
    // The configured state goes out at once; the physical outputs are enumerated afterwards (pactl is slow).
    notify_update();
    schedule_update(true);
}

// --- presets -------------------------------------------------------------------------------------

fn unique_names(value: &Value) -> Vec<String> {
    let mut result: Vec<String> = Vec::new();
    for item in value.as_array().map(Vec::as_slice).unwrap_or_default() {
        let name = js::to_string(item).trim().to_owned();
        if !name.is_empty() && !result.contains(&name) { result.push(name); }
    }
    result
}

/// The parameters of `audio/presets/save` (TS `saveAudioPreset`).
pub struct PresetRequest { pub name: String, pub include_volumes: bool, pub include_outputs: bool, pub volume_interfaces: Value, pub output_interfaces: Value,
    pub output_mappings: Value, pub volume_states: Value, pub physical_output_names: Value, pub physical_output_states: Value }

pub async fn save_preset(request: PresetRequest) -> Value {
    let name = request.name.trim().to_owned();
    if name.is_empty() { return json!({"error": "missing preset name"}); }
    if !request.include_volumes && !request.include_outputs { return json!({"error": "preset is empty"}); }
    let mut preset = json!({"name": name});

    if request.include_volumes {
        let (mut volumes, mut mutes, mut states) = (Map::new(), Map::new(), Map::new());
        {
            let audio = audio();
            let selected = { let names = unique_names(&request.volume_interfaces); if names.is_empty() { audio.data.keys().cloned().collect() } else { names } };
            for key in selected {
                let Some(state) = audio.data.get(&key) else { continue };
                let over = &request.volume_states[&key];
                let volume = js::to_number(over.get("volume").filter(|v| !v.is_null()).or_else(|| state.get("current_volume")).unwrap_or(&Value::Null));
                let muted = over["muted"].as_bool().unwrap_or(state["muted"] == json!(true));
                if !volume.is_finite() { continue; }
                let safe = js::number(normalize_volume_for(&audio.data, &key, volume));
                volumes.insert(key.clone(), safe.clone());
                mutes.insert(key.clone(), json!(muted));
                states.insert(key.clone(), json!({"volume": safe, "muted": muted, "per_link_control": state["per_link_control"] == json!(true), "link_volumes": normalize_link_volumes(&state["link_volumes"])}));
            }
        }

        let mut physical = Map::new();
        let available = available_outputs().await;
        let wanted = { let names = unique_names(&request.physical_output_names); if names.is_empty() { available.iter().map(|o| js::to_string(&o["name"])).collect() } else { names } };
        for output_name in wanted {
            let Some(output) = available.iter().find(|item| item["name"] == output_name.as_str() || item["id"] == output_name.as_str()) else { continue };
            let key = js::to_string(&output["name"]);
            let over = &request.physical_output_states[&key];
            let volume = js::to_number(over.get("volume").filter(|v| !v.is_null()).unwrap_or(&output["volume"]));
            let muted = over["muted"].as_bool().unwrap_or(output["muted"] == json!(true));
            if !volume.is_finite() { continue; }
            physical.insert(key, json!({"volume": js::number(normalize_volume(volume)), "muted": muted}));
        }
        preset["volumes"] = Value::Object(volumes);
        preset["mutes"] = Value::Object(mutes);
        preset["interface_states"] = Value::Object(states);
        preset["physical_outputs"] = Value::Object(physical);
    }

    if request.include_outputs {
        let cables: Vec<Value> = virtual_cable::cables().into_iter().map(|cable| {
            let mut entry = json!({"id": cable.id, "name": cable.name, "enabled": cable.enabled});
            if let Some(channels) = cable.channels { entry["channels"] = json!(channels); }
            entry
        }).collect();
        let mut outputs = Map::new();
        {
            let audio = audio();
            let selected = { let names = unique_names(&request.output_interfaces); if names.is_empty() { audio.data.keys().cloned().collect() } else { names } };
            for key in selected {
                let Some(state) = audio.data.get(&key) else { continue };
                if !is_enabled(&state["pipewire_sink"]) { continue; }
                let mapped = request.output_mappings.get(&key).filter(|value| value.is_array());
                outputs.insert(key, json!(match mapped { Some(list) => normalize_linked_outputs(list), None => linked_outputs_of(state) }));
            }
        }
        preset["outputs"] = Value::Object(outputs);
        preset["virtual_audio_cables"] = Value::Array(cables);
    }

    audio().presets.insert(name, preset.clone());
    save_presets();
    notify_presets();
    json!({"saved": true, "preset": preset})
}

/// TS `deleteAudioPreset`.
pub fn delete_preset(name: &str) -> Value {
    let name = name.trim().to_owned();
    if name.is_empty() { return json!({"error": "missing preset name"}); }
    if audio().presets.remove(&name).is_none() { return json!({"error": "unknown preset"}); }
    save_presets();
    notify_presets();
    json!({"deleted": true, "name": name})
}

/// TS `applyAudioPreset`.
pub async fn apply_preset(name: &str) -> Value {
    let name = name.trim().to_owned();
    let Some(preset) = audio().presets.get(&name).cloned() else { return json!({"error": "unknown preset"}) };

    if preset["virtual_audio_cables"].is_array() {
        // PORT-LINK(virtual cables): updateVirtualAudioCableSettings + syncVirtualAudioCableConfiguration.
        if let Err(error) = crate::config::settings::update(&json!({"virtual_audio_cables": preset["virtual_audio_cables"]})) { log::warn(&error.to_string()); }
        cable_runtime::sync().await;
    }

    let mut interfaces: Vec<String> = Vec::new();
    for key in ["outputs", "volumes", "mutes", "interface_states"] {
        for name in preset[key].as_object().map(|map| map.keys().cloned().collect::<Vec<_>>()).unwrap_or_default() { if !interfaces.contains(&name) { interfaces.push(name); } }
    }
    futures_util::future::join_all(interfaces.iter().map(|key| apply_preset_interface(key, &preset))).await;

    let physical = preset["physical_outputs"].as_object().cloned().unwrap_or_default();
    for (output, state) in &physical {
        let volume = js::to_number(&state["volume"]);
        let result: Result<(), String> = async {
            if volume.is_finite() { pulse::set_sink_volume(output, normalize_volume(volume)).await?; }
            pulse::set_sink_mute(output, state["muted"] == json!(true)).await
        }.await;
        if let Err(error) = result { log::warn(&format!("applying physical output state for {output} failed:")); log::warn(&error); }
    }

    save_volumes();
    notify_update();
    if physical.is_empty() { schedule_update(true); }
    else { refresh_outputs(true).await; notify_outputs(); }
    json!({"applied": true, "name": name})
}

async fn apply_preset_interface(key: &str, preset: &Value) {
    let (pipewire, exists) = { let audio = audio(); (audio.data.get(key).is_some_and(|state| is_enabled(&state["pipewire_sink"])), audio.data.contains_key(key)) };
    if !exists { return; }

    if pipewire && preset["outputs"][key].is_array() {
        let linked = normalize_linked_outputs(&preset["outputs"][key]);
        if let Some(state) = audio().data.get_mut(key) { set_linked(state, &linked); }
        sink::setup(key, &linked, false).await;
    }

    let state = &preset["interface_states"][key];
    let volume = js::to_number(state.get("volume").filter(|v| !v.is_null()).unwrap_or(&preset["volumes"][key]));
    let muted = state["muted"].as_bool().unwrap_or(preset["mutes"][key] == json!(true));
    if volume.is_finite() {
        // The saved restore volume first; a muted preset then mutes without discarding it.
        let safe = normalize_volume_for(&audio().data, key, volume);
        set_volume(key, safe, false, false).await;
        if muted { set_volume(key, 0.0, false, false).await; }
    }

    // Per-link state comes after the interface volume, because that write sets every link.
    if let Some(per_link) = state["per_link_control"].as_bool() {
        {
            let mut guard = audio();
            let audio = &mut *guard;
            let Some(current) = audio.data.get_mut(key) else { return };
            current["per_link_control"] = json!(per_link);
            let mut links = normalize_link_volumes(&current["link_volumes"]);
            links.extend(normalize_link_volumes(&state["link_volumes"]));
            current["link_volumes"] = Value::Object(links);
            if per_link { ensure_link_volumes(&mut audio.data, key); }
        }
        if pipewire { write_interface_volume(key).await; }
    }
}

// --- startup -------------------------------------------------------------------------------------

/// TS `initAudio`.
pub async fn init() {
    let config = config_with_defaults();
    let saved = read_json(&volume_path(), "saved audio volumes");
    {
        let presets = match read_json(&presets_path(), "audio presets") { Value::Object(map) => map, _ => Map::new() };
        let mut audio = audio();
        audio.presets = presets;
        audio.data = Map::new();
    }

    // Only a fallback for sinks without linked outputs.
    let default_output = pulse::default_sink_name().await;
    futures_util::future::join_all(config.iter().map(|(key, settings)| init_interface(key, settings, &saved[key.as_str()], default_output.as_deref()))).await;

    // The fallback links are persisted too, so the next start reuses them.
    save_volumes();
    send_update(false).await;
    notify_presets();
    sink::start_subscription();
}

async fn init_interface(key: &str, settings: &Value, saved: &Value, default_output: Option<&str>) {
    let saved_links = !saved["linked_outputs"].is_null() || !saved["linked_output"].is_null();
    let first_non_null = |values: [&Value; 4]| values.into_iter().find(|value| !value.is_null()).cloned().unwrap_or(Value::Null);
    let mut linked = normalize_linked_outputs(&first_non_null([&saved["linked_outputs"], &saved["linked_output"], &settings["linked_outputs"], &settings["linked_output"]]));
    linked = sink::apply_cable_routing(key, linked);

    // An empty saved list means the user unlinked everything; only without saved links the default output is used.
    if !saved_links && is_enabled(&settings["pipewire_sink"]) && linked.is_empty() {
        if let Some(default) = default_output.filter(|name| !pulse::is_streambot_sink(name, None)) {
            linked = vec![default.to_owned()];
            log::regular(&format!("no linked audio output configured for {key}, using default output {default}"));
        }
    }

    let saved_volume = js::to_number(&saved["current_volume"]);
    let volume = if saved["current_volume"].is_null() || !saved_volume.is_finite() { normalize_volume(number_of(&[settings.get("default_volume")], 0.2)) } else { normalize_volume(saved_volume) };
    let muted = saved["muted"] == json!(true);
    let output_volume = if muted { 0.0 } else { volume };

    let mut state = settings.as_object().cloned().unwrap_or_default();
    state.insert("current_volume".into(), js::number(volume));
    state.insert("muted".into(), json!(muted));
    state.insert("linked_outputs".into(), json!(linked));
    state.insert("linked_output".into(), linked.first().map_or(Value::Null, |first| json!(first)));
    state.insert("per_link_control".into(), json!(saved["per_link_control"] == json!(true)));
    state.insert("link_volumes".into(), Value::Object(normalize_link_volumes(&saved["link_volumes"])));
    let pipewire = is_enabled(&state.get("pipewire_sink").cloned().unwrap_or(Value::Null));
    {
        let mut audio = audio();
        audio.data.insert(key.to_owned(), Value::Object(state));
        if saved["per_link_control"] == json!(true) { ensure_link_volumes(&mut audio.data, key); }
    }

    if pipewire { sink::initialize(key, &linked, output_volume).await; }
    else { set_volume(key, output_volume, false, false).await; }
}

pub mod cable_runtime {
    //! PORT-LINK(virtual cables): the sinks and the WebRTC publisher of the cables follow in their own slice.
    pub async fn sync() {}
}

pub fn register_apis() -> Result<(), String> { api::register() }

/// A pretend sound server for the tests that need one (the real `pactl` is never run in tests).
#[cfg(test)]
pub(crate) mod test_support {
    use super::pulse;
    use std::sync::{Arc, Mutex};

    /// The audio state is global and the files live in a temp folder: the tests that use it run one after the other.
    pub static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[derive(Default)]
    struct World {
        calls: Vec<String>,
        sinks: Vec<String>,
        /// (id, module line)
        modules: Vec<(u32, String)>,
        /// sink-input id -> (volume percent, muted)
        inputs: std::collections::HashMap<u32, (u32, bool)>,
        next_id: u32,
    }

    #[derive(Clone)]
    pub struct FakePactl(Arc<Mutex<World>>);

    impl FakePactl {
        pub fn install() -> Self {
            let world = Arc::new(Mutex::new(World { next_id: 10, ..World::default() }));
            let shared = world.clone();
            pulse::set_runner(Some(Arc::new(move |args: Vec<String>| {
                let world = shared.clone();
                Box::pin(async move { respond(&mut world.lock().unwrap(), &args) })
            })));
            Self(world)
        }
        pub fn add_sink(&self, name: &str) { self.0.lock().unwrap().sinks.push(name.to_owned()); }
        pub fn uninstall(&self) { pulse::set_runner(None); }
        pub fn calls(&self) -> Vec<String> { self.0.lock().unwrap().calls.clone() }
        pub fn module_count(&self, needle: &str) -> usize { self.0.lock().unwrap().modules.iter().filter(|(_, line)| line.contains(needle)).count() }
    }

    fn respond(world: &mut World, args: &[String]) -> Result<String, String> {
        world.calls.push(args.join(" "));
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        match words.as_slice() {
            ["get-default-sink"] => Ok("alsa_out\n".to_owned()),
            ["list", "sinks", "short"] => Ok(world.sinks.iter().enumerate().map(|(index, name)| format!("{index}\t{name}\tmodule\ts16le 2ch\tRUNNING\n")).collect()),
            ["list", "modules", "short"] => Ok(world.modules.iter().map(|(id, line)| format!("{id}\t{line}\n")).collect()),
            ["list", "sink-inputs"] => Ok(world.modules.iter().filter(|(_, line)| line.contains("module-loopback")).map(|(id, _)| {
                let input = id + 100;
                let (volume, muted) = world.inputs.get(&input).copied().unwrap_or((100, false));
                format!("Sink Input #{input}\n\tOwner Module: {id}\n\tSink: 1\n\tMute: {}\n\tVolume: front-left: 1 / {volume}% / 0 dB\n\n", if muted { "yes" } else { "no" })
            }).collect()),
            ["load-module", kind, rest @ ..] => {
                world.next_id += 1;
                let id = world.next_id;
                if let Some(name) = rest.iter().find_map(|arg| arg.strip_prefix("sink_name=")) { world.sinks.push(name.to_owned()); }
                world.modules.push((id, format!("{kind} {}", rest.join(" "))));
                Ok(format!("{id}\n"))
            }
            ["unload-module", id] => { world.modules.retain(|(known, _)| known.to_string() != *id); Ok(String::new()) }
            ["set-sink-input-volume", id, percent] => {
                let (input, volume) = (id.parse::<u32>().unwrap(), percent.trim_end_matches('%').parse::<u32>().unwrap());
                world.inputs.entry(input).or_insert((100, false)).0 = volume;
                Ok(String::new())
            }
            ["set-sink-input-mute", id, flag] => { world.inputs.entry(id.parse().unwrap()).or_insert((100, false)).1 = *flag == "1"; Ok(String::new()) }
            ["set-sink-volume" | "set-sink-mute", ..] => Ok(String::new()),
            other => Err(format!("fake pactl: unexpected {other:?}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data_with(state: Value) -> Map<String, Value> { json!({"alert": state}).as_object().unwrap().clone() }

    #[test]
    fn volumes_are_clamped_and_snapped_to_the_step() {
        let data = data_with(json!({"min_range": 0, "max_range": 1, "steps_range": 0.05}));
        assert_eq!(normalize_volume_for(&data, "alert", 0.76), 0.75);
        assert_eq!(normalize_volume_for(&data, "alert", 3.0), 1.0);
        assert_eq!(normalize_volume_for(&data, "alert", f64::NAN), 0.0);
        let ranged = data_with(json!({"min_range": 0.2, "max_range": 0.6, "steps_range": 0.1}));
        assert_eq!(normalize_volume_for(&ranged, "alert", 0.0), 0.2);
        assert_eq!(normalize_volume_for(&ranged, "alert", 1.0), 0.6);
        assert_eq!(normalize_volume_for(&Map::new(), "nope", 0.333), 0.33);
    }

    #[test]
    fn linked_outputs_are_normalized() {
        assert_eq!(normalize_linked_outputs(&json!([" a ", "a", "", "b", 3])), vec!["a", "b", "3"]);
        assert_eq!(normalize_linked_outputs(&json!(" x ")), vec!["x"]);
        assert!(normalize_linked_outputs(&json!(null)).is_empty() && normalize_linked_outputs(&json!("  ")).is_empty());
        assert_eq!(linked_outputs_of(&json!({"linked_output": "o"})), vec!["o"]);
        assert_eq!(linked_outputs_of(&json!({"linked_outputs": [], "linked_output": "o"})), Vec::<String>::new());
    }

    #[test]
    fn link_volumes_follow_the_per_link_control() {
        let mut data = data_with(json!({"current_volume": 0.5, "per_link_control": true, "linked_outputs": ["a", "b"], "link_volumes": {"a": 0.9, "x": "bad"}}));
        assert_eq!(link_volume(&data, "alert", Some("a")), 0.9);
        assert_eq!(link_volume(&data, "alert", Some("b")), 0.5);
        ensure_link_volumes(&mut data, "alert");
        assert_eq!(data["alert"]["link_volumes"], json!({"a": 0.9, "b": 0.5}));
        data["alert"]["per_link_control"] = json!(false);
        assert_eq!(link_volume(&data, "alert", Some("a")), 0.5);
        data["alert"]["muted"] = json!(true);
        assert_eq!((effective_interface_volume(&data, "alert"), effective_link_volume(&data, "alert", None)), (0.0, 0.0));
    }

    #[test]
    fn muting_keeps_the_last_volume() {
        let mut data = data_with(json!({"current_volume": 0.4, "muted": false}));
        apply_volume_state(&mut data, "alert", 0.0);
        assert_eq!((data["alert"]["muted"].clone(), data["alert"]["current_volume"].clone()), (json!(true), json!(0.4)));
        apply_volume_state(&mut data, "alert", 0.7);
        assert_eq!((data["alert"]["muted"].clone(), data["alert"]["current_volume"].clone()), (json!(false), json!(0.7)));
    }

    #[test]
    fn config_values_are_typed_like_the_conf_parser() {
        assert_eq!((parse_config_value("0.8"), parse_config_value("true"), parse_config_value("'x'"), parse_config_value("")), (json!(0.8), json!(true), json!("x"), Value::Null));
        assert_eq!(parse_config_value("{\"a\": 1}"), json!({"a": 1}));
        assert_eq!(config_with_defaults()["music"]["default_volume"], json!(0.25));
    }

    use super::test_support::SERIAL;

    #[tokio::test]
    async fn presets_are_saved_and_restore_the_volumes() {
        let _serial = SERIAL.lock().await;
        let dir = std::env::temp_dir().join(format!("streambot-audio-test-{}", uuid::Uuid::new_v4()));
        *TEST_ROOT.lock().unwrap() = Some(dir.clone());
        audio().data = data_with(json!({"current_volume": 0.5, "muted": false, "pipewire_sink": false, "min_range": 0, "max_range": 1, "steps_range": 0.01}));
        audio().presets.clear();

        let request = |name: &str| PresetRequest { name: name.into(), include_volumes: true, include_outputs: false, volume_interfaces: json!([]), output_interfaces: json!([]),
            output_mappings: Value::Null, volume_states: Value::Null, physical_output_names: json!([]), physical_output_states: Value::Null };
        assert_eq!(save_preset(request("  ")).await["error"], "missing preset name");
        let saved = save_preset(request("quiet")).await;
        assert_eq!(saved["preset"]["volumes"], json!({"alert": 0.5}));
        assert_eq!(saved["preset"]["interface_states"]["alert"]["per_link_control"], false);
        assert!(std::fs::read_to_string(dir.join("streambot-audio-presets.json")).unwrap().contains("\n    \"quiet\""));

        set_volume("alert", 0.9, false, true).await;
        assert_eq!(audio().data["alert"]["current_volume"], json!(0.9));
        assert!(std::fs::read_to_string(dir.join("streambot-audio.json")).unwrap().contains("0.9"));
        assert_eq!(apply_preset("quiet").await["applied"], true);
        assert_eq!(audio().data["alert"]["current_volume"], json!(0.5));

        assert_eq!(apply_preset("nope").await["error"], "unknown preset");
        assert_eq!(delete_preset("quiet")["deleted"], true);
        assert_eq!(delete_preset("quiet")["error"], "unknown preset");
        audio().data = Map::new();
        *TEST_ROOT.lock().unwrap() = None;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn startup_restores_the_saved_state_and_routes_through_the_cable() {
        let _serial = SERIAL.lock().await;
        let dir = std::env::temp_dir().join(format!("streambot-audio-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("streambot-audio.json"), json!({
            "tts": {"current_volume": 0.4, "muted": true, "linked_outputs": ["usb"]},
            "music": {"current_volume": 0.6, "muted": false, "per_link_control": true, "link_volumes": {"usb": 0.9}, "linked_outputs": ["usb"]},
        }).to_string()).unwrap();
        *TEST_ROOT.lock().unwrap() = Some(dir.clone());
        let fake = super::test_support::FakePactl::install();
        fake.add_sink("alsa_out");
        fake.add_sink("usb");

        init().await;
        let state = data();
        // The default settings carry alert/tts/music over the "overlay" cable, so nothing is empty and the
        // default output is not needed; saved links stay and the cable comes on top.
        assert_eq!((state["alert"]["linked_outputs"].clone(), state["alert"]["current_volume"].clone()), (json!(["streambot_virtual_overlay"]), json!(0.8)));
        assert_eq!((state["tts"]["linked_outputs"].clone(), state["tts"]["muted"].clone(), state["tts"]["current_volume"].clone()), (json!(["usb", "streambot_virtual_overlay"]), json!(true), json!(0.4)));
        assert_eq!(state["music"]["link_volumes"], json!({"usb": 0.9, "streambot_virtual_overlay": 0.6}));
        assert!(fake.calls().iter().any(|call| call.starts_with("load-module module-null-sink sink_name=streambot_tts ")));
        // The state was persisted again, including the fallback link.
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("streambot-audio.json")).unwrap()).unwrap();
        assert_eq!(saved["alert"]["linked_outputs"], json!(["streambot_virtual_overlay"]));
        assert_eq!(saved["tts"]["muted"], true);

        audio().data = Map::new();
        audio().outputs.clear();
        fake.uninstall();
        *TEST_ROOT.lock().unwrap() = None;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn json_is_written_with_four_spaces() {
        assert_eq!(pretty(&json!({"a": [1]})), "{\n    \"a\": [\n        1\n    ]\n}");
    }
}
