//! The alert queue (TS AlertHelper, `api/Alert/*`, AlertMacroTask): alerts are shown one after the
//! other. A second ticker starts the first alert (start macros, then idle macros in the
//! background), counts its duration down for the overlay, and ends it (end macros, speech).
//! `recovery/remove_event` (TS `removeEventFromQuery`) is a no-op: nothing in TS fills the list it edits.
use super::assets;
use crate::{abstracts::{api::{api_error, FnApi}, macro_task::{MacroTask, TaskFuture, Variables}}, interactions, internal::{log, runtime},
    macros::{self, js, template::{interpolate_value, to_js_string}}, server::{apis::register, registry}, twitch::message_links};
use serde_json::{json, Map, Value};
use std::{sync::{atomic::{AtomicBool, Ordering}, Mutex, MutexGuard}, time::{Duration, Instant}};
use tokio::task::JoinHandle;

struct Alert {
    id: u64,
    data: Map<String, Value>,
    /// When the shown alert ends; the countdown for the overlay and the interaction use it.
    deadline: Option<Instant>,
    idle: Option<JoinHandle<()>>,
    /// The interaction work this alert holds until it is over.
    work: Option<(String, String)>,
}

#[derive(Default)]
struct Queue { alerts: Vec<Alert>, active: Vec<String>, next_id: u64 }

static QUEUE: Mutex<Queue> = Mutex::new(Queue { alerts: Vec::new(), active: Vec::new(), next_id: 0 });
static RUNNING: AtomicBool = AtomicBool::new(false);

fn queue() -> MutexGuard<'static, Queue> { QUEUE.lock().unwrap_or_else(|e| e.into_inner()) }

fn text(data: &Map<String, Value>, key: &str) -> Option<String> { data.get(key).filter(|v| !v.is_null()).map(js::to_string) }
fn flag(data: &Map<String, Value>, key: &str) -> bool { data.get(key).is_some_and(js::truthy) }
fn event_uuid(data: &Map<String, Value>) -> Option<String> { text(data, "event-uuid") }
fn number(data: &Map<String, Value>, key: &str) -> f64 { Some(data.get(key).map_or(0.0, js::to_number)).filter(|n| n.is_finite()).unwrap_or(0.0) }

/// The interaction an alert belongs to: `interaction_uuid` or the one in its variables.
fn interaction_of(data: &Map<String, Value>) -> Option<String> {
    text(data, "interaction_uuid").or_else(|| data.get("variables").and_then(|v| v.get("interactionUuid")).filter(|v| !v.is_null()).map(js::to_string))
}

impl Queue {
    fn find(&mut self, id: u64) -> Option<&mut Alert> { self.alerts.iter_mut().find(|alert| alert.id == id) }
}

fn update<R>(id: u64, change: impl FnOnce(&mut Alert) -> R) -> Option<R> { queue().find(id).map(change) }

fn snapshot(id: u64) -> Option<Map<String, Value>> { update(id, |alert| alert.data.clone()) }

fn with_action(data: &Map<String, Value>, action: &str) -> Value {
    let mut shown = data.clone();
    shown.insert("action".into(), json!(action));
    Value::Object(shown)
}

fn increment_idle_run(data: &mut Map<String, Value>) {
    let run = number(data, "idleRunId") + 1.0;
    data.insert("idleRunId".into(), js::number(run));
}

// ---- adding and removing ----------------------------------------------------------------------

/// TS `addAlert`; whether the alert is the only one in the queue.
pub fn add(mut alert: Map<String, Value>) -> bool {
    for key in ["video", "sound"] {
        if alert.get(key).is_some_and(js::truthy) { let shown = js::to_string(&alert[key]); alert.insert(key.into(), json!(shown)); }
    }
    if !alert.get("channel").is_some_and(js::truthy) { alert.insert("channel".into(), json!("general")); }
    let uuid = event_uuid(&alert).or_else(|| text(&alert, "eventUuid"));
    // TS also read the interaction of the running task from its async context (`getCurrentInteractionUuid`); here every
    // interaction passes its uuid in the variables of the macros it runs, which the lines above read.
    let interaction = text(&alert, "interaction_uuid").or_else(|| text(&alert, "interactionUuid"))
        .or_else(|| alert.get("variables").and_then(|v| v.get("interactionUuid")).filter(|v| !v.is_null()).map(js::to_string))
        .or_else(|| uuid.clone().filter(|uuid| interactions::has_interaction(uuid)));
    let mut work = None;
    if let Some(interaction) = &interaction {
        alert.insert("interaction_uuid".into(), json!(interaction));
        let mut variables = alert.get("variables").and_then(Value::as_object).cloned().unwrap_or_default();
        variables.insert("interactionUuid".into(), json!(interaction));
        alert.insert("variables".into(), Value::Object(variables));
        interactions::extend(interaction, number(&alert, "duration"), uuid.as_deref());
        let label = format!("alert {}", uuid.clone().or_else(|| text(&alert, "asset")).unwrap_or_else(|| "unknown".to_owned()));
        if interactions::begin_work(interaction, &label) { work = Some((interaction.clone(), label)); }
    }
    let mut queue = queue();
    let id = queue.next_id;
    queue.next_id += 1;
    queue.alerts.push(Alert { id, data: alert, deadline: None, idle: None, work });
    queue.alerts.len() == 1
}

fn complete_work(work: Option<(String, String)>) {
    if let Some((interaction, label)) = work { interactions::end_work(&interaction, &label); }
}

/// Takes alerts out of the queue: the one with `id`, or (without `id`) all of an event.
/// Returns what was removed.
fn remove(id: Option<u64>, uuid: Option<&str>, release_work: bool) -> Vec<Map<String, Value>> {
    let mut removed = Vec::new();
    let mut works = Vec::new();
    {
        let mut queue = queue();
        let exact = id.is_some_and(|id| queue.alerts.iter().any(|alert| alert.id == id));
        let matching: Vec<u64> = queue.alerts.iter()
            .filter(|alert| if exact { Some(alert.id) == id } else { uuid.is_some() && event_uuid(&alert.data).as_deref() == uuid })
            .map(|alert| alert.id).collect();
        for found in matching {
            let Some(index) = queue.alerts.iter().position(|alert| alert.id == found) else { continue };
            let mut alert = queue.alerts.remove(index);
            alert.data.insert("active".into(), json!(false));
            alert.data.insert("ending".into(), json!(true));
            increment_idle_run(&mut alert.data);
            if let Some(shown) = event_uuid(&alert.data)
                && let Some(position) = queue.active.iter().position(|active| *active == shown) { queue.active.remove(position); }
            if release_work { works.push(alert.work.take()); }
            removed.push(alert.data);
        }
        let uuid = uuid.map(str::to_owned).or_else(|| removed.first().and_then(event_uuid));
        if let Some(uuid) = uuid
            && !queue.alerts.iter().any(|alert| event_uuid(&alert.data).as_deref() == Some(uuid.as_str())) { crate::twitch::events::release(&uuid); message_links::unlink_event(&uuid); }
    }
    for work in works { complete_work(work); }
    removed
}

/// TS `removeAlertByEventUuid`.
pub fn remove_by_event_uuid(uuid: &str) {
    if !uuid.is_empty() { remove(None, Some(uuid), true); }
}

/// TS `isAlertActive`.
#[allow(dead_code)] // read by the music and TTS ports
pub fn is_active(uuid: Option<&str>) -> bool {
    let queue = queue();
    match uuid { None => !queue.active.is_empty(), Some(uuid) => queue.active.iter().any(|active| active == uuid) }
}

// ---- macros -----------------------------------------------------------------------------------

/// TS `getMacroList`: a list, a JSON list in text, or one macro name.
fn macro_list(macros: &Value) -> Vec<String> {
    match macros {
        Value::Array(entries) => entries.iter().map(to_js_string).filter(|name| !name.is_empty()).collect(),
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() { return Vec::new(); }
            match serde_json::from_str::<Value>(trimmed) { Ok(parsed) => macro_list(&parsed), Err(_) => vec![trimmed.to_owned()] }
        }
        other if !js::truthy(other) => Vec::new(),
        other => { log::warn(&format!("invalid alert macro config: {other}")); Vec::new() }
    }
}

async fn run_macros(macros: &Value, variables: &Value, phase: &str) {
    for name in macro_list(macros) {
        log::regular(&format!("trigger alert {phase} macro: {name}"));
        macros::trigger(&name, variables.as_object().cloned().unwrap_or_default()).await;
    }
}

fn first_of(data: &Map<String, Value>, keys: [&str; 2]) -> Value { keys.iter().find_map(|key| data.get(*key).filter(|v| !v.is_null())).cloned().unwrap_or(Value::Null) }

/// The variables the macros of an alert get (TS `buildAlertVariables`).
fn build_variables(alert: &Map<String, Value>) -> Value {
    let mut variables = alert.get("variables").and_then(Value::as_object).cloned().unwrap_or_default();
    let mut safe = alert.clone();
    for key in ["variables", "start_macros", "startMacros", "idle_macros", "idleMacros", "end_macros", "endMacros", "startMacrosFinished"] { safe.shift_remove(key); }
    variables.insert("alert".into(), Value::Object(safe));
    for (key, source) in [("eventUuid", "event-uuid"), ("message", "message"), ("asset", "asset"), ("channel", "channel")] {
        match alert.get(source) { Some(value) => { variables.insert(key.into(), value.clone()); } None => { variables.shift_remove(key); } }
    }
    Value::Object(variables)
}

// ---- lifecycle --------------------------------------------------------------------------------

async fn start_lifecycle(id: u64) {
    let Some(data) = snapshot(id) else { return };
    let variables = data.get("variables").cloned().unwrap_or(Value::Null);
    run_macros(&first_of(&data, ["start_macros", "startMacros"]), &variables, "start").await;
    // The alert may have been removed or ended while its start macros ran.
    let Some(data) = snapshot(id).filter(|data| flag(data, "active") && !flag(data, "ending")) else { return };
    let run = number(&data, "idleRunId");
    let idle = first_of(&data, ["idle_macros", "idleMacros"]);
    let variables = data.get("variables").cloned().unwrap_or(Value::Null);
    let handle = runtime::spawn(async move {
        if macro_list(&idle).is_empty() { return; }
        let still_idle = snapshot(id).is_some_and(|data| flag(&data, "active") && !flag(&data, "ending") && number(&data, "idleRunId") == run);
        if still_idle { run_macros(&idle, &variables, "idle").await; }
    });
    update(id, |alert| alert.idle = Some(handle));
}

/// TS `finishAlertLifecycle`: end macros, wait for the speech and the idle macros, leave the queue.
/// Returns the alert as it ended.
async fn finish_lifecycle(id: u64) -> Option<Map<String, Value>> {
    let mut data = update(id, |alert| {
        alert.data.insert("active".into(), json!(false));
        alert.data.insert("ending".into(), json!(true));
        increment_idle_run(&mut alert.data);
        alert.data.clone()
    })?;
    let variables = data.get("variables").cloned().unwrap_or_else(|| build_variables(&data));
    run_macros(&first_of(&data, ["end_macros", "endMacros"]), &variables, "end").await;
    while snapshot(id).is_some_and(|alert| flag(&alert, "speak") && !flag(&alert, "speakFinished")) { tokio::time::sleep(Duration::from_millis(100)).await; }
    if let Some(idle) = update(id, |alert| alert.idle.take()).flatten() { let _ = idle.await; }
    if let Some(removed) = remove(Some(id), None, false).into_iter().next() { data = removed; }
    if queue().alerts.is_empty() {
        super::theme::show_color(None);
    }
    Some(data)
}

/// TS `startAlertSpeech`: the alert's speech runs on its own; `speakFinished` follows when it ended.
fn start_speech(id: u64) {
    let Some(alert) = snapshot(id) else { return };
    let text = |key: &str| alert.get(key).filter(|v| !v.is_null()).map(js::to_string);
    let message = alert.get("speak_message").filter(|v| !v.is_null()).or_else(|| alert.get("message")).filter(|v| js::truthy(v)).map(js::to_string);
    let finish = move |finished: bool| { update(id, |alert| alert.data.insert("speakFinished".into(), json!(finished))); };
    let (true, Some(message)) = (flag(&alert, "speak"), message) else { finish(true); return };
    finish(false);
    let (uuid, locale, voice) = (text("event-uuid"), text("locale").unwrap_or_default(), text("voice").unwrap_or_default());
    runtime::spawn(async move {
        crate::tts::speak(&message, uuid.as_deref(), &locale, &voice).await;
        finish(true);
    });
}

fn countdown(id: u64) -> Option<(Instant, Map<String, Value>)> { update(id, |alert| alert.deadline.map(|deadline| (deadline, alert.data.clone()))).flatten() }

/// One second of the queue (TS `initialAlerts` interval).
async fn tick() {
    let all: Vec<Value> = queue().alerts.iter().map(|alert| Value::Object(alert.data.clone())).collect();
    registry::notify("notify_alert_query", Value::Array(all));
    let Some((id, data)) = queue().alerts.first().map(|alert| (alert.id, alert.data.clone())) else { return };

    if flag(&data, "active") {
        if let Some((deadline, _)) = countdown(id) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                // The countdown and the interaction ETA use the same deadline: no drift from counting ticks.
                let seconds = js::number((remaining.as_secs_f64()).ceil().max(1.0));
                if let Some(shown) = update(id, |alert| { alert.data.insert("duration".into(), seconds); alert.data.clone() }) { registry::notify("notify_alert", with_action(&shown, "show")); }
                return;
            }
            update(id, |alert| alert.data.insert("duration".into(), json!(0)));
        } else if number(&data, "duration") > 0.0 {
            // An alert that became active before its timing state existed.
            let seconds = number(&data, "duration").max(0.0);
            let shown = update(id, |alert| { alert.deadline = Some(Instant::now() + Duration::from_secs_f64(seconds)); alert.data.clone() });
            if let Some(shown) = shown {
                if let Some(interaction) = interaction_of(&shown) { interactions::mark_alert_started(&interaction, seconds, event_uuid(&shown).as_deref()); }
                registry::notify("notify_alert", with_action(&shown, "show"));
            }
            return;
        }
    } else if number(&data, "duration") > 0.0 {
        let started = update(id, |alert| {
            let data = &mut alert.data;
            data.insert("active".into(), json!(true));
            data.insert("ending".into(), json!(false));
            let speak = flag(data, "speak");
            data.insert("speakFinished".into(), json!(!speak));
            increment_idle_run(data);
            let variables = build_variables(data);
            data.insert("variables".into(), variables);
            event_uuid(data)
        });
        let Some(uuid) = started else { return };
        if let Some(uuid) = uuid { let mut queue = queue(); if !queue.active.contains(&uuid) { queue.active.push(uuid); } }
        if let Some(color) = data.get("color").filter(|color| js::truthy(color)) { super::theme::show_color(Some(&js::to_string(color))); }
        if let Some(wled) = snapshot(id).and_then(|data| data.get("wled").filter(|wled| js::truthy(wled)).cloned()) { crate::led::wled::set_led_color(&wled).await; }
        start_lifecycle(id).await;
        let Some(data) = snapshot(id).filter(|data| flag(data, "active") && !flag(data, "ending")) else { return };
        let seconds = number(&data, "duration").max(0.0);
        update(id, |alert| alert.deadline = Some(Instant::now() + Duration::from_secs_f64(seconds)));
        // Both clocks start at the same instant: right before the first visible notification.
        if let Some(interaction) = interaction_of(&data) { interactions::mark_alert_started(&interaction, seconds, event_uuid(&data).as_deref()); }
        registry::notify("notify_alert", with_action(&data, "show"));
        start_speech(id);
        return;
    }

    let work = update(id, |alert| alert.work.take()).flatten();
    if let Some(ended) = finish_lifecycle(id).await { registry::notify("notify_alert", with_action(&ended, "hide")); }
    complete_work(work);
}

/// Starts the ticker.
pub fn init() {
    runtime::spawn(async {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            if RUNNING.swap(true, Ordering::SeqCst) { continue; }
            tick().await;
            RUNNING.store(false, Ordering::SeqCst);
        }
    });
}

// ---- macro channel and APIs -------------------------------------------------------------------

/// TS `calculateTTSduration`: seconds to speak `text` plus ten.
pub fn tts_duration(text: &str) -> u64 {
    let words = text.split_whitespace().count().max(1) as f64;
    ((words / 150.0) * 60.0).round() as u64 + 10
}

/// The WLED controls of an asset with the `[wled <name>]` defaults of the `.env` under them.
fn merge_wled_defaults(value: &Value) -> Value {
    let configs = assets::wled_configs();
    Value::Object(assets::normalize_wled_controls(value).into_iter().map(|(name, control)| {
        let mut merged = configs.get(&name).and_then(Value::as_object).cloned().unwrap_or_default();
        merged.extend(control.as_object().cloned().unwrap_or_default());
        (name, Value::Object(merged))
    }).collect())
}

pub struct AlertMacroTask;
impl MacroTask for AlertMacroTask {
    fn channel(&self) -> &'static str { "alert" }
    fn handle<'a>(&'a self, _method: &'a str, data: Value, variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            let data = data.as_object().cloned().unwrap_or_default();
            let given = |key: &str| data.get(key).filter(|v| !v.is_null()).cloned();
            let asset = given("asset");
            let name = asset.as_ref().map(js::to_string).unwrap_or_default();
            let Some(raw_theme) = assets::get(&name).await else {
                log::warn(&format!("no theme found for {}", asset.as_ref().map_or("undefined".to_owned(), js::to_string)));
                return Ok(());
            };
            let event_uuid = given("eventUuid").or_else(|| variables.get("eventUuid").filter(|v| !v.is_null()))
                .map_or_else(|| format!("macro_{}", uuid::Uuid::new_v4()), |v| js::to_string(&v));
            let mut template_variables = variables.snapshot();
            template_variables.insert("asset".into(), asset.clone().unwrap_or(Value::Null));
            template_variables.insert("eventUuid".into(), json!(event_uuid));
            let template_variables = Value::Object(template_variables);

            let theme = interpolate_value(&raw_theme, &template_variables);
            let themed = |key: &str| theme.get(key).filter(|v| !v.is_null()).cloned();
            let speak = data.get("speak") == Some(&json!(true));
            let provided = given("message");
            let message = if speak || provided.is_none() { themed("message").map_or_else(String::new, |m| js::to_string(&m)) } else { js::to_string(&provided.clone().unwrap()) };
            let message = macros::template::fill(&message, &template_variables);
            let speak_message = match &provided { Some(own) => macros::template::fill(&js::to_string(own), &template_variables), None => message.clone() };
            let duration = if speak { json!(tts_duration(&message)) } else { themed("duration").unwrap_or(json!(15)) };

            let mut alert = Map::new();
            let mut put = |key: &str, value: Option<Value>| { if let Some(value) = value { alert.insert(key.to_owned(), value); } };
            put("asset", asset);
            put("sound", themed("sound"));
            put("duration", Some(duration));
            put("color", themed("color"));
            put("icon", themed("icon"));
            put("message", Some(json!(message)));
            put("event-uuid", Some(json!(event_uuid)));
            put("speak", Some(json!(speak)));
            put("speak_message", speak.then(|| json!(speak_message)));
            put("locale", if speak { given("locale") } else { None });
            put("voice", if speak { given("voice") } else { None });
            put("video", themed("video"));
            put("wled", Some(merge_wled_defaults(theme.get("wled").unwrap_or(&Value::Null))));
            put("volume", themed("volume"));
            put("image", themed("image"));
            put("channel", themed("channel"));
            for key in ["start_macros", "idle_macros", "end_macros"] { put(key, Some(themed(key).unwrap_or_else(|| json!([])))); }
            put("variables", Some(template_variables));
            add(alert);
            Ok(())
        })
    }
}

/// `dummy_alert` (TS DummyAlertMacroTask): a message-only alert without an asset.
pub struct DummyAlertMacroTask;
impl MacroTask for DummyAlertMacroTask {
    fn channel(&self) -> &'static str { "dummy_alert" }
    fn handle<'a>(&'a self, _method: &'a str, data: Value, variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            let given = |key: &str| data.get(key).filter(|v| !v.is_null()).cloned();
            let Some(message) = data.get("message").filter(|message| js::truthy(message)).cloned() else { log::warn("dummy_alert requires message"); return Ok(()) };
            let event_uuid = given("event_uuid").or_else(|| given("eventUuid")).or_else(|| variables.get("eventUuid").filter(|v| !v.is_null()))
                .map_or_else(|| format!("macro_{}", uuid::Uuid::new_v4()), |v| js::to_string(&v));
            let duration = match data.get("duration") { Some(Value::String(mode)) if mode == "tts" => json!(tts_duration(&js::to_string(&message))), _ => given("duration").unwrap_or(json!(5)) };
            let mut alert = Map::new();
            alert.insert("dummy".into(), json!(true));
            alert.insert("duration".into(), duration);
            alert.insert("icon".into(), given("icon").unwrap_or(json!("")));
            alert.insert("message".into(), message);
            alert.insert("event-uuid".into(), json!(event_uuid));
            alert.insert("speak".into(), given("speak").unwrap_or(json!(false)));
            add(alert);
            Ok(())
        })
    }
}

pub fn register_task() { macros::register_task(AlertMacroTask); macros::register_task(DummyAlertMacroTask); }

pub fn register_apis() -> Result<(), String> {
    register(FnApi::post("alert", "alert", |data| async move {
        if data.get("state").is_some_and(js::truthy) && data["state"] != "add" { return api_error("invalid state"); }
        let payload = match data.get("data") { Some(inner) if inner.is_object() => inner.clone(), _ => data.clone() };
        if !js::truthy(&payload) { return api_error("missing data"); }
        log::regular("queue legacy alert interaction");
        let field = |key: &str| payload.get(key).filter(|v| !v.is_null()).map(js::to_string);
        let name = ["name", "asset", "message"].iter().find_map(|key| field(key)).unwrap_or_else(|| "API Alert".to_owned());
        let duration = Some(payload.get("duration").map_or(0.0, js::to_number)).filter(|n| n.is_finite()).unwrap_or(0.0);
        let interaction = interactions::enqueue(interactions::Options {
            uuid: None, name, source: interactions::queue::Source::Api, user: None, estimated_duration: duration,
            execute: move |current: interactions::queue::Interaction| async move {
                let mut alert = payload.as_object().cloned().unwrap_or_default();
                let uuid = alert.get("event-uuid").filter(|v| !v.is_null()).map_or_else(|| current.uuid.clone(), js::to_string);
                let mut variables = alert.get("variables").and_then(Value::as_object).cloned().unwrap_or_default();
                variables.insert("eventUuid".into(), json!(uuid));
                variables.insert("interactionUuid".into(), json!(current.uuid));
                alert.insert("interaction_uuid".into(), json!(current.uuid));
                alert.insert("event-uuid".into(), json!(uuid));
                alert.insert("variables".into(), Value::Object(variables));
                add(alert);
                Ok(())
            },
        });
        json!({"interaction": interaction})
    }))?;
    // TS `RemoveEventApi`: the manual way to free an event that waits for alerts that never end.
    register(FnApi::post("recovery/remove_event", "remove_event", |data| async move {
        crate::twitch::events::release(&data.get("event-uuid").filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default());
        Value::Null
    }))?;
    register(FnApi::post("alert/remove", "remove_alert", |data| async move {
        remove_by_event_uuid(&data.get("event-uuid").filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default());
        Value::Null
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alert(uuid: &str, duration: f64) -> Map<String, Value> {
        json!({"asset": "a", "event-uuid": uuid, "duration": duration, "message": "hi"}).as_object().unwrap().clone()
    }

    #[tokio::test]
    async fn a_dummy_alert_needs_a_message_and_shows_it_without_an_asset() {
        let run = |data: Value| async move { DummyAlertMacroTask.handle("show", data, &Variables::default()).await.unwrap() };
        run(json!({"event_uuid": "dummy-none", "duration": 3})).await;
        run(json!({"event_uuid": "dummy-1", "message": "one two three", "duration": "tts", "speak": true})).await;
        run(json!({"eventUuid": "dummy-2", "message": "hi", "icon": "x"})).await;
        let shown = |uuid: &str| queue().alerts.iter().find(|alert| event_uuid(&alert.data).as_deref() == Some(uuid)).map(|alert| alert.data.clone());
        assert!(shown("dummy-none").is_none());
        let first = shown("dummy-1").unwrap();
        assert_eq!((first["dummy"].clone(), first["duration"].clone(), first["speak"].clone(), first["icon"].clone(), first["channel"].clone()), (json!(true), json!(11), json!(true), json!(""), json!("general")));
        let second = shown("dummy-2").unwrap();
        assert_eq!((second["duration"].clone(), second["speak"].clone(), second["icon"].clone()), (json!(5), json!(false), json!("x")));
        remove_by_event_uuid("dummy-1");
        remove_by_event_uuid("dummy-2");
    }

    #[tokio::test]
    async fn an_alert_that_ends_normally_releases_its_event() {
        let uuid = "finish-release-test";
        crate::twitch::events::hold_for_test(uuid);
        // Not whether it is the first one: other tests use the queue at the same time.
        add(alert(uuid, 60.0));
        let id = queue().alerts.iter().find(|alert| event_uuid(&alert.data).as_deref() == Some(uuid)).map(|alert| alert.id).unwrap();
        assert!(crate::twitch::events::is_queried(uuid));
        assert!(finish_lifecycle(id).await.is_some());
        assert!(!crate::twitch::events::is_queried(uuid), "the normal end of an alert goes through remove()");
    }

    #[tokio::test]
    async fn a_macro_alert_carries_the_event_uuid_of_its_variables() {
        let uuid = "macro-hold-test";
        crate::twitch::events::hold_for_test(uuid);
        let variables = Variables::new(json!({"eventUuid": uuid}).as_object().unwrap().clone());
        DummyAlertMacroTask.handle("show", json!({"message": "hi", "duration": 60}), &variables).await.unwrap();
        let id = queue().alerts.iter().find(|alert| event_uuid(&alert.data).as_deref() == Some(uuid)).map(|alert| alert.id).expect("queued with the event's uuid");
        assert!(finish_lifecycle(id).await.is_some());
        assert!(!crate::twitch::events::is_queried(uuid));
    }

    #[test]
    fn macro_lists_accept_lists_json_and_names() {
        assert_eq!(macro_list(&json!(["a", "", "b"])), ["a", "b"]);
        assert_eq!(macro_list(&json!(" a ")), ["a"]);
        assert_eq!(macro_list(&json!("[\"x\", \"y\"]")), ["x", "y"]);
        assert!(macro_list(&json!("")).is_empty() && macro_list(&Value::Null).is_empty() && macro_list(&json!(false)).is_empty());
        assert!(macro_list(&json!(5)).is_empty(), "invalid config only warns");
    }

    #[test]
    fn macros_get_the_alert_without_its_own_macros() {
        let mut alert = alert("e1", 5.0);
        alert.insert("start_macros".into(), json!(["s"]));
        alert.insert("variables".into(), json!({"user": "x", "message": "old"}));
        let variables = build_variables(&alert);
        assert_eq!(variables["user"], "x");
        assert_eq!((variables["eventUuid"].clone(), variables["message"].clone(), variables["asset"].clone()), (json!("e1"), json!("hi"), json!("a")));
        assert!(variables["alert"].get("start_macros").is_none() && variables["alert"].get("variables").is_none() && variables["alert"]["duration"] == 5.0);
        assert!(variables.get("channel").is_none(), "absent fields are not invented");
    }

    #[test]
    fn speech_duration_counts_words() {
        assert_eq!(tts_duration("one two three"), 11);
        assert_eq!(tts_duration(""), 10);
        assert_eq!(tts_duration(&"word ".repeat(150)), 70);
    }

    /// The queue is global: this test only uses its own event uuids.
    #[test]
    fn alerts_queue_up_and_leave_by_event() {
        let mut first = alert("queue-test-1", 5.0);
        first.insert("sound".into(), json!(12));
        let _ = add(first);
        add(alert("queue-test-1", 5.0));
        add(alert("queue-test-2", 5.0));
        let stored = |uuid: &str| queue().alerts.iter().filter(|a| event_uuid(&a.data).as_deref() == Some(uuid)).map(|a| a.data.clone()).collect::<Vec<_>>();
        assert_eq!(stored("queue-test-1").len(), 2);
        assert_eq!((stored("queue-test-1")[0]["sound"].clone(), stored("queue-test-1")[0]["channel"].clone()), (json!("12"), json!("general")));
        assert_eq!(remove(None, Some("queue-test-1"), true).len(), 2);
        assert!(stored("queue-test-1").is_empty() && stored("queue-test-2").len() == 1);
        let removed = remove(None, Some("queue-test-2"), true);
        assert_eq!((removed[0]["active"].clone(), removed[0]["ending"].clone(), removed[0]["idleRunId"].clone()), (json!(false), json!(true), json!(1)));
    }
}
