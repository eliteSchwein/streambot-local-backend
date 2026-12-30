//! The virtual sink of every interface and the loopbacks that carry it to the linked outputs
//! (TS AudioHelper `setupPipewireAudioSink` and everything around it). Volumes are put on the
//! loopback sink-inputs; the sink itself stays at 100%.
use super::{apply_volume_state, audio, effective_interface_volume, effective_link_volume, is_enabled, is_per_link_control, link_volume, normalize_link_volumes, normalize_linked_outputs,
    normalize_volume, normalize_volume_for, pulse::{self, block_muted, block_volume, blocks}, save_volumes, virtual_cable, volumes_equal, write_pending};
use crate::{internal::log, macros::js};
use regex::Regex;
use serde_json::{json, Value};
use std::{collections::{HashMap, HashSet}, sync::{Arc, LazyLock, Mutex}, time::Duration};
use tokio::time::sleep;
#[cfg(not(test))]
use crate::internal::runtime;
use super::{notify_outputs, notify_update, refresh_outputs};

#[cfg(not(test))]
const SUBSCRIPTION_DEBOUNCE: Duration = Duration::from_millis(75);
#[cfg(not(test))]
const SUBSCRIPTION_RESTART_DELAY: Duration = Duration::from_millis(1000);

/// The waits for the sound server to settle; they are skipped in the tests.
fn settle(milliseconds: u64) -> Duration { if cfg!(test) { Duration::from_millis(1) } else { Duration::from_millis(milliseconds) } }
const NO_FALLBACK_PROPERTIES: [&str; 2] = ["node.dont-fallback=true", "node.linger=true"];

#[derive(Default)]
struct Loopbacks {
    module_ids: HashMap<String, Vec<String>>,
    /// Per interface: loopback module -> its target output (`None` = the default output).
    module_outputs: HashMap<String, HashMap<String, Option<String>>>,
    /// Per interface: loopback sink-input -> owning module.
    input_modules: HashMap<String, HashMap<String, String>>,
}

static LOOPBACKS: LazyLock<Mutex<Loopbacks>> = LazyLock::new(|| Mutex::new(Loopbacks::default()));
static SETUP_LOCKS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn loopbacks() -> std::sync::MutexGuard<'static, Loopbacks> { LOOPBACKS.lock().unwrap_or_else(|e| e.into_inner()) }

fn sink_name(interface: &str) -> String { pulse::streambot_sink_name(interface) }

fn data_snapshot() -> serde_json::Map<String, Value> { audio().data.clone() }

// --- routing through the virtual cables ------------------------------------------------------------

/// TS `applyConfiguredVirtualCableRouting`: a cable carries the interfaces of its `channels`.
pub fn apply_cable_routing(interface: &str, linked: Vec<String>) -> Vec<String> {
    let mut result = normalize_linked_outputs(&json!(linked));
    for cable in virtual_cable::cables() {
        let Some(channels) = &cable.channels else { continue };
        let name = virtual_cable::sink_name(&cable.id);
        result.retain(|output| *output != name);
        if cable.enabled && channels.iter().any(|channel| channel == interface) { result.push(name); }
    }
    normalize_linked_outputs(&json!(result))
}

/// TS `syncVirtualAudioCableRouting`: after the cables changed, every interface is rebuilt for its routing.
pub async fn sync_cable_routing() {
    let mut tasks = Vec::new();
    let keys: Vec<String> = audio().data.keys().cloned().collect();
    for key in keys {
        let (previous, linked, wanted) = {
            let mut guard = audio();
            let Some(state) = guard.data.get(&key) else { continue };
            if !is_enabled(&state["pipewire_sink"]) { continue; }
            let previous = super::linked_outputs_of(state);
            let linked = apply_cable_routing(&key, previous.clone());
            if previous == linked { continue; }
            super::set_linked(&mut guard.data[&key], &linked);
            let wanted = effective_interface_volume(&guard.data, &key);
            (previous, linked, wanted)
        };
        let _ = previous;
        tasks.push(async move { setup(&key, &linked, false).await; set_output_volume(&key, wanted).await; });
    }
    futures_util::future::join_all(tasks).await;
    save_volumes();
    notify_update();
    refresh_outputs(true).await;
    notify_outputs();
}

// --- setup of the sink and its loopbacks -----------------------------------------------------------

/// TS `setupPipewireAudioSink`: calls for the same interface never overlap, so no duplicate loopbacks appear.
pub async fn setup(interface: &str, outputs: &[String], stabilize: bool) {
    let lock = SETUP_LOCKS.lock().unwrap_or_else(|e| e.into_inner()).entry(interface.to_owned()).or_default().clone();
    let _guard = lock.lock().await;
    setup_internal(interface, outputs, stabilize).await;
}

struct ExistingLoopback { module_id: String, output: Option<String>, no_fallback: bool }

fn target_key(output: &Option<String>) -> String { output.clone().unwrap_or_else(|| "__default__".to_owned()) }

async fn setup_internal(interface: &str, outputs: &[String], stabilize: bool) {
    let sink = sink_name(interface);
    let wanted: Vec<Option<String>> = normalize_linked_outputs(&json!(outputs)).into_iter().map(Some).collect();

    ensure_sink(&sink).await;
    // Checking the sink state and scanning the loopbacks are independent.
    let (_, existing) = tokio::join!(
        async { if stabilize { force_alive_with_retry(&sink, 12, settle(150)).await } else { force_alive(&sink).await } },
        existing_loopbacks(interface),
    );

    let wanted_keys: HashSet<String> = wanted.iter().map(target_key).collect();
    let mut used_keys: HashSet<String> = HashSet::new();
    let (mut kept, mut to_unload): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    let mut module_outputs: HashMap<String, Option<String>> = HashMap::new();
    for loopback in existing {
        let key = target_key(&loopback.output);
        // Loopbacks from before node.dont-fallback was set fall back to the default output silently.
        let outdated = loopback.output.is_some() && !loopback.no_fallback;
        if outdated || !wanted_keys.contains(&key) || used_keys.contains(&key) { to_unload.push(loopback.module_id); continue; }
        used_keys.insert(key);
        module_outputs.insert(loopback.module_id.clone(), loopback.output);
        kept.push(loopback.module_id);
    }
    futures_util::future::join_all(to_unload.iter().map(|id| async move { let _ = pulse::run(&["unload-module", id]).await; })).await;

    let missing: Vec<Option<String>> = wanted.iter().filter(|output| !used_keys.contains(&target_key(output))).cloned().collect();
    let data = data_snapshot();
    let created = futures_util::future::join_all(missing.iter().map(|output| {
        let volume = effective_link_volume(&data, interface, output.as_deref());
        load_loopback(interface, &sink, output.clone(), volume)
    })).await;
    for (id, output) in created.iter().zip(&missing) { if let Some(id) = id { module_outputs.insert(id.clone(), output.clone()); } }

    let mut module_ids = kept;
    for id in created.into_iter().flatten() { if !module_ids.contains(&id) { module_ids.push(id); } }
    {
        let mut loopbacks = loopbacks();
        loopbacks.module_outputs.insert(interface.to_owned(), module_outputs);
        loopbacks.module_ids.insert(interface.to_owned(), module_ids);
    }

    if wanted.is_empty() {
        force_alive(&sink).await;
        return;
    }

    sleep(settle(25)).await;

    // The null sink state can be restored slightly after the module is created. The sink stays at
    // 100% and unmuted; the interface volume is on the loopback sink-inputs.
    if stabilize { force_alive_with_retry(&sink, 12, settle(150)).await } else { force_alive(&sink).await }
}

async fn ensure_sink(sink: &str) {
    if sink_exists(sink).await { return; }
    let properties = [format!("device.description={sink}"), format!("node.description={sink}"), format!("node.nick={sink}"), "node.virtual=true".into(), "node.hidden=true".into(),
        "device.api=virtual".into(), "media.class=Audio/Sink".into()].join(" ");
    let args = ["load-module".to_owned(), "module-null-sink".to_owned(), format!("sink_name={sink}"), format!("sink_properties={properties}")];
    if let Err(error) = pulse::run_owned(&args).await {
        if sink_exists(sink).await { return; }
        log::warn(&format!("creating pipewire sink {sink} failed:"));
        log::warn(&error);
    }
}

/// Ends an interface: its loopbacks and its sink.
pub async fn remove(interface: &str) {
    setup(interface, &[], false).await;
    let sink = sink_name(interface);
    let Ok(modules) = pulse::run(&["list", "modules", "short"]).await else { return };
    for line in modules.lines().filter(|line| line.split_whitespace().any(|part| part.strip_prefix("sink_name=") == Some(sink.as_str()))) {
        if let Some(id) = line.split_whitespace().next() { let _ = pulse::run(&["unload-module", id]).await; }
    }
}

async fn sink_exists(sink: &str) -> bool {
    pulse::run(&["list", "sinks", "short"]).await.is_ok_and(|output| output.lines().any(|line| line.split_whitespace().nth(1) == Some(sink)))
}

async fn existing_loopbacks(interface: &str) -> Vec<ExistingLoopback> {
    let sink = sink_name(interface);
    let Ok(modules) = pulse::run(&["list", "modules", "short"]).await else { return Vec::new() };
    modules.lines().filter(|line| line.contains("module-loopback") && line.contains(&format!("source={sink}.monitor"))).filter_map(|line| {
        let module_id = line.split_whitespace().next()?.to_owned();
        Some(ExistingLoopback { module_id, output: parse_loopback_sink(line), no_fallback: line.contains("node.dont-fallback=true") })
    }).collect()
}

/// TS `parsePipewireLoopbackSinkName`: the `sink=` argument of a loopback module line.
fn parse_loopback_sink(line: &str) -> Option<String> {
    Regex::new(r"(?:^|\s)sink=(\S+)").ok()?.captures(line).map(|found| found[1].trim().to_owned()).filter(|name| !name.is_empty())
}

async fn load_loopback(interface: &str, sink: &str, output: Option<String>, initial_volume: f64) -> Option<String> {
    // pactl percentages are cubic, PipeWire stream volumes are linear.
    let linear = normalize_volume(initial_volume).powi(3);
    // Start at the wanted volume: WirePlumber starts every new loopback at 100%, and the later
    // correction would be an audible burst.
    let mut properties = vec![format!("state.default-volume={linear:.6}")];
    let mut args = vec!["load-module".to_owned(), "module-loopback".to_owned(), format!("source={sink}.monitor"), "latency_msec=30".to_owned()];
    if let Some(output) = &output {
        args.push(format!("sink={output}"));
        // Never fall back to the default output when the target is missing; wait unlinked instead.
        properties.extend(NO_FALLBACK_PROPERTIES.iter().map(|property| (*property).to_owned()));
    }
    args.push(format!("sink_input_properties=\"{}\"", properties.join(" ")));
    match pulse::run_owned(&args).await {
        Ok(id) => Some(id.trim().to_owned()).filter(|id| !id.is_empty()),
        Err(error) => {
            log::warn(&format!("loading loopback for {interface}{} failed:", output.map(|name| format!(" -> {name}")).unwrap_or_default()));
            log::warn(&error);
            None
        }
    }
}

async fn force_alive(sink: &str) {
    if pulse::set_sink_mute(sink, false).await.is_ok() { let _ = pulse::set_sink_volume(sink, 1.0).await; }
}

async fn force_alive_with_retry(sink: &str, attempts: u32, delay: Duration) {
    for attempt in 0..attempts {
        force_alive(sink).await;
        if attempt + 1 < attempts { sleep(delay).await; }
    }
}

// --- loopback sink-inputs --------------------------------------------------------------------------

fn block_id(block: &str) -> &str { block.lines().next().unwrap_or_default().trim() }

fn owner_module(block: &str) -> Option<&str> {
    block.lines().find_map(|line| line.trim_start().strip_prefix("Owner Module:")).map(str::trim)
        .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Resolve the current stream IDs and their modules from the same server snapshot.
fn input_ids(interface: &str, blocks: &[&str]) -> Vec<String> {
    let source = format!("{}.monitor", sink_name(interface));
    let mut state = loopbacks();
    let module_ids = state.module_ids.get(interface);
    let mut ids = Vec::new();
    let mut input_modules = HashMap::new();
    for block in blocks {
        let id = block_id(block);
        if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_digit()) { continue; }
        if let Some(module) = owner_module(block).filter(|module| module_ids.is_some_and(|ids| ids.iter().any(|id| id == module))) {
            ids.push(id.to_owned());
            input_modules.insert(id.to_owned(), module.to_owned());
        } else if owner_module(block).is_none() {
            let is_loopback = block.contains("module-loopback") || block.contains("application.name = \"PulseAudio Loopback\"")
                || block.contains("application.name = \"PipeWire\"") || block.contains("media.name = \"Loopback");
            if is_loopback && block.contains(&source) { ids.push(id.to_owned()); }
        }
    }
    state.input_modules.insert(interface.to_owned(), input_modules);
    ids
}

async fn find_input_ids(interface: &str) -> Vec<String> {
    let Ok(output) = pulse::run(&["list", "sink-inputs"]).await else { return Vec::new() };
    input_ids(interface, &blocks(&output, "Sink Input #"))
}

/// The output (link target) of a loopback sink-input: `None` when unknown, `Some(None)` for the default output.
fn input_output(interface: &str, input_id: &str) -> Option<Option<String>> {
    let loopbacks = loopbacks();
    let module = loopbacks.input_modules.get(interface)?.get(input_id)?;
    loopbacks.module_outputs.get(interface)?.get(module).cloned()
}

async fn force_inputs_volume(interface: &str, input_ids: &[String], volume: f64) {
    let safe = normalize_volume(volume);
    futures_util::future::join_all(input_ids.iter().map(|id| async move {
        let result: Result<(), String> = async {
            pulse::run(&["set-sink-input-mute", id, "0"]).await?;
            pulse::run(&["set-sink-input-volume", id, &format!("{}%", (safe * 100.0).round() as i64)]).await.map(|_| ())
        }.await;
        if let Err(error) = result { log::warn(&format!("forcing volume for {interface} sink-input {id} failed:")); log::warn(&error); }
    })).await;
}

/// TS `applyPipewireSinkInputsVolume`: with per-link control every loopback gets its link volume; 0 silences all.
async fn apply_inputs_volume(interface: &str, input_ids: &[String], channel_volume: f64) {
    let data = data_snapshot();
    if !is_per_link_control(&data, interface) || channel_volume <= 0.0 {
        force_inputs_volume(interface, input_ids, channel_volume).await;
        return;
    }
    let mut groups: Vec<(f64, Vec<String>)> = Vec::new();
    for id in input_ids {
        let volume = match input_output(interface, id) { None => channel_volume, Some(output) => link_volume(&data, interface, output.as_deref()) };
        match groups.iter_mut().find(|(known, _)| *known == volume) { Some((_, ids)) => ids.push(id.clone()), None => groups.push((volume, vec![id.clone()])) }
    }
    futures_util::future::join_all(groups.iter().map(|(volume, ids)| force_inputs_volume(interface, ids, *volume))).await;
}

/// TS `setPipewireSinkOutputVolume`: the interface volume onto its loopbacks.
pub async fn set_output_volume(interface: &str, volume: f64) {
    let safe = normalize_volume(volume);
    force_alive(&sink_name(interface)).await;
    let mut ids = find_input_ids(interface).await;
    if ids.is_empty() {
        // A new loopback can appear a fraction later; one short retry, an interactive slider must not wait long.
        sleep(settle(40)).await;
        ids = find_input_ids(interface).await;
        if ids.is_empty() {
            if audio().data.get(interface).is_some_and(|state| !super::linked_outputs_of(state).is_empty()) {
                log::warn(&format!("{} loopback sink-input not found", sink_name(interface)));
            }
            return;
        }
    }
    apply_inputs_volume(interface, &ids, safe).await;
}

/// Forces the volume until the loopback sink-inputs exist and were set twice in a row with the
/// same streams: a later retry would only repeat the same command.
async fn force_output_volume_retry(interface: &str, volume: f64, attempts: u32, delay: Duration) {
    let safe = normalize_volume(volume);
    let mut previous: Option<Vec<String>> = None;
    for attempt in 0..attempts {
        let ids = find_input_ids(interface).await;
        if !ids.is_empty() {
            apply_inputs_volume(interface, &ids, safe).await;
            if previous.as_ref() == Some(&ids) { return; }
            previous = Some(ids);
        }
        if attempt + 1 < attempts { sleep(delay).await; }
    }
}

/// TS `getPipewireSinkOutputVolume`: what the first loopback plays at (0 when muted).
pub async fn output_volume(interface: &str) -> Option<f64> {
    let output = pulse::run(&["list", "sink-inputs"]).await.ok()?;
    let blocks = blocks(&output, "Sink Input #");
    let ids = input_ids(interface, &blocks);
    let volumes: Vec<f64> = ids.iter().filter_map(|id| {
        let block = blocks.iter().find(|block| block_id(block) == id)?;
        if block_muted(block) { return Some(0.0); }
        block_volume(block).map(|volume| volume.clamp(0.0, 1.0))
    }).collect();
    volumes.first().copied()
}

/// TS `getPipewireLinkVolumes`: output -> current volume of its link (0 when muted).
async fn link_volumes(interface: &str) -> HashMap<String, f64> {
    let mut result = HashMap::new();
    let Ok(output) = pulse::run(&["list", "sink-inputs"]).await else { return result };
    let blocks = blocks(&output, "Sink Input #");
    for id in input_ids(interface, &blocks) {
        let Some(Some(output_name)) = input_output(interface, &id) else { continue };
        let Some(block) = blocks.iter().find(|block| block_id(block) == id) else { continue };
        if block_muted(block) { result.insert(output_name, 0.0); }
        else if let Some(volume) = block_volume(block) { result.insert(output_name, volume.clamp(0.0, 1.0)); }
    }
    result
}

/// TS `initializePipewireAudioSink`. The sink keeps being forced alive while the loopback volume is
/// applied: the two are independent, so the boot only waits for the longer one.
pub async fn initialize(interface: &str, outputs: &[String], volume: f64) {
    setup(interface, outputs, false).await;
    let sink = sink_name(interface);
    let loopback_volume = async {
        if outputs.is_empty() { return; }
        set_output_volume(interface, volume).await;
        // The loopback sink-input can appear late; force the volume again so it does not stay at 0%.
        force_output_volume_retry(interface, volume, 8, settle(150)).await;
    };
    tokio::join!(force_alive_with_retry(&sink, 12, settle(150)), loopback_volume);
    if outputs.is_empty() { return; }
    let actual = output_volume(interface).await;
    apply_volume_state(&mut audio().data, interface, actual.unwrap_or(volume));
}

/// TS `getActivePipewireSinkLinks`: which outputs the loopbacks really play to.
pub async fn active_links(names_by_id: &HashMap<String, String>) -> HashMap<String, Vec<String>> {
    let mut result: HashMap<String, Vec<String>> = HashMap::new();
    let Ok(output) = pulse::run(&["list", "sink-inputs"]).await else { return result };
    let blocks = blocks(&output, "Sink Input #");
    let sink_re = Regex::new(r"\n\s*Sink:\s*(\d+)").expect("static pattern");
    let keys: Vec<String> = audio().data.iter().filter(|(_, state)| is_enabled(&state["pipewire_sink"])).map(|(key, _)| key.clone()).collect();
    for key in keys {
        let ids = input_ids(&key, &blocks);
        let mut outputs = Vec::new();
        for block in &blocks {
            if !ids.iter().any(|id| id == block_id(block)) { continue; }
            let Some(name) = sink_re.captures(block).and_then(|found| names_by_id.get(&found[1]).cloned()) else { continue };
            if !outputs.contains(&name) { outputs.push(name); }
        }
        if let Some(state) = audio().data.get_mut(&key) {
            state["actual_linked_output"] = outputs.first().map_or(Value::Null, |first| json!(first));
            state["actual_linked_outputs"] = json!(outputs);
        }
        result.insert(key, outputs);
    }
    result
}

// --- readback --------------------------------------------------------------------------------------

/// TS `refreshPipewireSinkVolumes`: takes over changes made outside (returns whether anything changed).
pub async fn refresh_volumes() -> bool {
    let keys: Vec<String> = audio().data.iter().filter(|(_, state)| is_enabled(&state["pipewire_sink"])).map(|(key, _)| key.clone()).collect();
    let changes = futures_util::future::join_all(keys.iter().map(|key| refresh_interface_volume(key))).await;
    let changed = changes.into_iter().any(|changed| changed);
    if changed { save_volumes(); }
    changed
}

async fn refresh_interface_volume(key: &str) -> bool {
    // A volume write in flight is authoritative; the readback could still see the previous value.
    if write_pending(key) { return false; }
    if is_per_link_control(&data_snapshot(), key) { return refresh_link_volumes(key).await; }

    let Some(raw) = output_volume(key).await else { return false };
    if write_pending(key) { return false; }

    let mut guard = audio();
    let audio = &mut *guard;
    let Some(state) = audio.data.get(key) else { return false };
    let current = js::to_number(state.get("current_volume").filter(|v| !v.is_null()).unwrap_or(&json!(0)));
    let muted = state["muted"] == json!(true);
    // Muted interfaces keep their previous non-zero volume.
    if raw <= 0.0 {
        if !muted { apply_volume_state(&mut audio.data, key, 0.0); return true; }
        return false;
    }
    let stepped = normalize_volume_for(&audio.data, key, raw);
    // The snapped value is not written back: an outside change is one update, not another event.
    if muted || !volumes_equal(current, stepped) { apply_volume_state(&mut audio.data, key, stepped); return true; }
    false
}

/// TS `refreshPipewireLinkVolumes`: every link keeps its volume; all links at 0 mean muted.
async fn refresh_link_volumes(key: &str) -> bool {
    let volumes = link_volumes(key).await;
    if write_pending(key) || volumes.is_empty() { return false; }
    let mut guard = audio();
    let audio = &mut *guard;
    let Some(state) = audio.data.get(key) else { return false };
    let muted = state["muted"] == json!(true);
    if volumes.values().all(|volume| *volume <= 0.0) {
        if muted { return false; }
        apply_volume_state(&mut audio.data, key, 0.0);
        return true;
    }
    let mut changed = false;
    if muted { audio.data[key]["muted"] = json!(false); changed = true; }
    let mut links = normalize_link_volumes(&audio.data[key]["link_volumes"]);
    for (output, volume) in volumes {
        let stepped = js::number(normalize_volume_for(&audio.data, key, volume));
        if links.get(&output).is_none_or(|previous| !volumes_equal(js::to_number(previous), js::to_number(&stepped))) { links.insert(output, stepped); changed = true; }
    }
    audio.data[key]["link_volumes"] = Value::Object(links);
    changed
}

// --- subscription ----------------------------------------------------------------------------------

/// Which `pactl subscribe` lines mean a change that matters (sinks, loopback streams, the default output).
pub fn is_relevant_event(line: &str) -> bool {
    let line = line.trim().to_lowercase();
    line.contains("on sink #") || line.contains("on sink-input #") || line.contains("on server")
}

#[cfg(not(test))]
async fn send_changed_update() {
    let previous_audio = super::data();
    let previous_outputs = super::outputs();
    let changed = refresh_volumes().await;
    refresh_outputs(true).await;
    if changed { crate::music::sync().await; }
    if super::data() != previous_audio { notify_update(); }
    if super::outputs() != previous_outputs { notify_outputs(); }
}

#[cfg(not(test))]
async fn restore_routing() {
    super::cable_runtime::sync().await;
    if let Err(error) = crate::bot2bot::audio::sync_devices().await { log::warn(&format!("audio outputs of other bots not restored: {error}")); }
    let interfaces = data_snapshot();
    futures_util::future::join_all(interfaces.iter().filter(|(_, state)| is_enabled(&state["pipewire_sink"])).map(|(key, state)| async move {
        let linked = super::linked_outputs_of(state);
        setup(key, &linked, false).await;
        if !linked.is_empty() { super::write_interface_volume(key).await; }
    })).await;
}

/// Follows `pactl subscribe`. A separate worker drains bursts without cancelling a running refresh.
#[cfg(not(test))]
pub fn start_subscription(connected_at_start: bool) {
    use tokio::io::{AsyncBufReadExt, BufReader};
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if STARTED.swap(true, std::sync::atomic::Ordering::SeqCst) { return; }
    let (refresh, mut pending) = tokio::sync::mpsc::channel(1);
    runtime::spawn(async move {
        while pending.recv().await.is_some() {
            sleep(SUBSCRIPTION_DEBOUNCE).await;
            let _ = pending.try_recv();
            send_changed_update().await;
        }
    });
    runtime::spawn(async move {
        let mut reconnecting = !connected_at_start;
        loop {
            let child = pulse::command().arg("subscribe").stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).kill_on_drop(true).spawn();
            match child {
                Ok(mut child) => {
                    if pulse::run(&["info"]).await.is_ok() {
                        if reconnecting {
                            log::notice("audio server reconnected, restoring Streambot routes");
                            restore_routing().await;
                            reconnecting = false;
                        }
                        let _ = refresh.try_send(());
                    }
                    if let Some(stdout) = child.stdout.take() {
                        let mut lines = BufReader::new(stdout).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            if is_relevant_event(&line) { let _ = refresh.try_send(()); }
                        }
                    }
                    let _ = child.wait().await;
                    if !reconnecting {
                        super::cable_runtime::server_disconnected();
                        *loopbacks() = Loopbacks::default();
                        log::warn("audio server subscription disconnected, reconnecting");
                        reconnecting = true;
                    }
                }
                Err(error) => { log::warn(&format!("starting pactl audio subscription failed: {error}")); }
            }
            sleep(SUBSCRIPTION_RESTART_DELAY).await;
        }
    });
}

#[cfg(test)]
pub fn start_subscription(_connected_at_start: bool) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_targets_are_read_from_the_module_line() {
        assert_eq!(parse_loopback_sink("12\tmodule-loopback\tsource=streambot_alert.monitor sink=alsa_output.pci latency_msec=30"), Some("alsa_output.pci".into()));
        assert_eq!(parse_loopback_sink("12\tmodule-loopback\tsource=streambot_alert.monitor latency_msec=30"), None);
    }

    #[test]
    fn only_sink_events_trigger_a_refresh() {
        assert!(is_relevant_event("Event 'change' on sink #3") && is_relevant_event("Event 'change' on sink-input #9") && is_relevant_event("Event 'change' on server #0"));
        assert!(!is_relevant_event("Event 'new' on client #5") && !is_relevant_event("Event 'change' on source #1"));
    }

    #[tokio::test]
    async fn sinks_and_loopbacks_follow_the_linked_outputs() {
        let _serial = crate::audio::test_support::SERIAL.lock().await;
        let fake = crate::audio::test_support::FakePactl::install();
        audio().data = json!({"alert": {"pipewire_sink": true, "current_volume": 0.5, "muted": false, "min_range": 0, "max_range": 1, "steps_range": 0.01}}).as_object().unwrap().clone();

        setup("alert", &["out1".to_owned(), "out2".to_owned()], false).await;
        assert!(fake.calls().iter().any(|call| call.starts_with("load-module module-null-sink sink_name=streambot_alert ")));
        let loopbacks: Vec<String> = fake.calls().into_iter().filter(|call| call.starts_with("load-module module-loopback")).collect();
        assert_eq!(loopbacks.len(), 2);
        assert!(loopbacks[0].contains("source=streambot_alert.monitor latency_msec=30 sink=out1 sink_input_properties=\"state.default-volume=0.125000 node.dont-fallback=true node.linger=true\""), "{}", loopbacks[0]);
        assert_eq!(fake.module_count("module-loopback"), 2);

        // A second setup keeps what exists and drops the output that is no longer wanted.
        setup("alert", &["out2".to_owned()], false).await;
        assert_eq!(fake.module_count("module-loopback"), 1);
        assert_eq!(fake.module_count("sink=out2"), 1);
        assert_eq!(fake.calls().iter().filter(|call| call.starts_with("load-module module-loopback")).count(), 2, "out2 was not recreated");

        set_output_volume("alert", 0.3).await;
        assert_eq!(output_volume("alert").await, Some(0.3));
        fake.replace_stream_ids();
        set_output_volume("alert", 0.4).await;
        assert_eq!(output_volume("alert").await, Some(0.4));

        let names = HashMap::from([("1".to_owned(), "out2".to_owned())]);
        assert_eq!(active_links(&names).await["alert"], ["out2"]);
        assert_eq!(audio().data["alert"]["actual_linked_output"], "out2");

        // Per-link control: out2 keeps its own volume while the channel is above 0.
        {
            let mut guard = audio();
            guard.data["alert"]["per_link_control"] = json!(true);
            guard.data["alert"]["link_volumes"] = json!({"out2": 0.8});
        }
        set_output_volume("alert", 0.3).await;
        assert_eq!(output_volume("alert").await, Some(0.8));
        set_output_volume("alert", 0.0).await;
        assert_eq!(output_volume("alert").await, Some(0.0));

        // No outputs at all: no loopbacks and no default-output fallback.
        setup("alert", &[], false).await;
        assert_eq!(fake.module_count("module-loopback"), 0);
        assert!(active_links(&names).await["alert"].is_empty());
        assert!(audio().data["alert"]["actual_linked_output"].is_null());
        assert_eq!(audio().data["alert"]["actual_linked_outputs"], json!([]));
        audio().data = serde_json::Map::new();
        fake.uninstall();
    }
}
