//! Overlay timers (TS TimerHelper, TimerApi, TimerMacroTask). Every second the active timers tick
//! and `notify_timer` tells the overlay; a finished timer can trigger a macro.
//! A timer can carry a callback that runs when it finishes (TS `registerTimerCallback`; the scene
//! rotation uses it) and be re-armed with `set_time` and `activate`.
use crate::macros::js;
use crate::{abstracts::{api::{api_error, FnApi}, macro_task::{MacroTask, TaskFuture, Variables}}, internal::{log, runtime}, macros, server::{apis::register, registry}};
use serde_json::{json, Map, Value};
use std::{future::Future, pin::Pin, sync::{Arc, Mutex}, time::Duration};

/// Runs on its own task when a timer finishes, after the timers are unlocked.
pub type Callback = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

struct Timer { name: String, time: i64, default_time: i64, active: bool, progress: f64, end: String, finished_macro: Option<String>, callback: Option<Callback> }

static TIMERS: Mutex<Vec<Timer>> = Mutex::new(Vec::new());

fn timers() -> std::sync::MutexGuard<'static, Vec<Timer>> { TIMERS.lock().unwrap_or_else(|e| e.into_inner()) }

/// TS `calcProgress`: percent of `max` already elapsed, 3 decimals.
fn progress(current: i64, max: i64) -> f64 {
    if max <= 0 { return 100.0; }
    let percent = (max - current) as f64 / max as f64 * 100.0;
    (((percent * 1000.0) + 0.5).floor() / 1000.0).clamp(0.0, 100.0)
}

impl Timer {
    /// The timer as the overlay sees it, plus the action.
    fn payload(&self, action: &str) -> Value {
        let mut object = Map::new();
        object.insert("name".into(), json!(self.name));
        object.insert("time".into(), json!(self.time));
        object.insert("defaultTime".into(), json!(self.default_time));
        object.insert("active".into(), json!(self.active));
        object.insert("progress".into(), js::number(self.progress));
        object.insert("end".into(), json!(self.end));
        if let Some(finished) = &self.finished_macro { object.insert("finished_macro".into(), json!(finished)); }
        object.insert("action".into(), json!(action));
        Value::Object(object)
    }
}

/// Seconds of `{time, unit}` (TS `getTimerSeconds`), `None` when invalid.
fn seconds(data: &Value) -> Option<i64> {
    let time = data.get("time").map_or(f64::NAN, js::to_number);
    let unit = data.get("unit").filter(|u| !u.is_null()).map_or("seconds".to_owned(), js::to_string);
    let multiplier = match unit.as_str() { "milliseconds" => 0.001, "seconds" => 1.0, "minutes" => 60.0, "hours" => 3600.0, _ => return None };
    time.is_finite().then(|| (time * multiplier + 0.5).floor() as i64)
}

fn name_of(data: &Value) -> String { data.get("name").filter(|n| !n.is_null()).map(js::to_string).unwrap_or_default().trim().to_owned() }

/// One second of every active timer; the notifications to send and the macros to trigger.
fn tick(timers: &mut [Timer]) -> (Vec<Value>, Vec<(String, Value)>, Vec<Callback>) {
    let (mut notes, mut finished, mut callbacks) = (Vec::new(), Vec::new(), Vec::new());
    for timer in timers.iter_mut().filter(|timer| timer.active) {
        timer.progress = progress(timer.time, timer.default_time);
        log::debug(&format!("timer {} defaultTime: {} time: {} progress: {}", timer.name, timer.default_time, timer.time, timer.progress));
        if timer.time == 0 {
            notes.push(timer.payload("finish"));
            timer.active = false;
            if let Some(name) = &timer.finished_macro {
                finished.push((name.clone(), json!({"timer": {"name": timer.name, "time": timer.time, "defaultTime": timer.default_time,
                    "progress": js::number(timer.progress), "end": timer.end, "finished_macro": name}})));
            }
            if let Some(callback) = &timer.callback { callbacks.push(callback.clone()); }
        } else {
            notes.push(timer.payload("update"));
            timer.time -= 1;
        }
    }
    (notes, finished, callbacks)
}

/// TS `getTimers`: the timers as the editor and the overlay see them (without an action).
pub fn list() -> Vec<Value> {
    timers().iter().map(|timer| { let mut payload = timer.payload("update"); if let Some(object) = payload.as_object_mut() { object.shift_remove("action"); } payload }).collect()
}

/// The `timers` template root: every timer under its name (`${timers.start.time}`).
fn template_timers() -> Value {
    Value::Object(list().into_iter().filter_map(|timer| Some((timer["name"].as_str()?.to_owned(), timer))).collect())
}

/// Starts the one-second ticker.
pub fn init() {
    runtime::spawn(async {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        loop {
            interval.tick().await;
            let (notes, finished, callbacks) = tick(&mut timers());
            for note in notes { registry::notify("notify_timer", note); }
            for callback in callbacks { runtime::spawn(async move { callback().await; }); }
            for (name, variables) in finished {
                let Value::Object(variables) = variables else { continue };
                runtime::spawn(async move { macros::trigger(&name, variables).await; });
            }
        }
    });
}

fn start(data: &Value) -> bool { start_with_callback(data, None) }

/// TS `startTimer`: the callback replaces the one of an existing timer of that name.
pub fn start_with_callback(data: &Value, callback: Option<Callback>) -> bool {
    let name = name_of(data);
    let Some(time) = seconds(data).filter(|time| *time > 0) else { return false };
    if name.is_empty() { return false; }
    let end = data.get("end").filter(|e| !e.is_null()).map(js::to_string).unwrap_or_else(|| "blink".into());
    let finished = data.get("finished_macro").filter(|m| !m.is_null()).map(js::to_string).unwrap_or_default().trim().to_owned();
    let timer = Timer { name: name.clone(), time, default_time: time, active: true, progress: 0.0,
        end: if end == "fade" { end } else { "blink".into() }, finished_macro: Some(finished).filter(|m| !m.is_empty()), callback };
    registry::notify("notify_timer", timer.payload("start"));
    let mut timers = timers();
    match timers.iter_mut().find(|existing| existing.name == name) { Some(existing) => *existing = timer, None => timers.push(timer) }
    true
}

/// Runs `change` on the named timer and tells the overlay; `false` when there is none.
fn with_timer(name: &str, action: &str, change: impl FnOnce(&mut Timer) -> bool) -> bool {
    let mut timers = timers();
    let Some(timer) = timers.iter_mut().find(|timer| timer.name == name) else { return false };
    if !change(timer) { return false; }
    registry::notify("notify_timer", timer.payload(action));
    true
}

fn add_time(name: &str, data: &Value) -> bool {
    let Some(time) = seconds(data).filter(|time| *time > 0) else { return false };
    with_timer(name, "update", |timer| {
        timer.time += time;
        timer.default_time += time;
        timer.progress = progress(timer.time, timer.default_time);
        true
    })
}

fn reduce_time(name: &str, data: &Value) -> bool {
    let Some(time) = seconds(data).filter(|time| *time > 0) else { return false };
    with_timer(name, "update", |timer| {
        timer.time = (timer.time - time).max(0);
        timer.default_time = timer.time.max(timer.default_time - time);
        timer.progress = progress(timer.time, timer.default_time);
        true
    })
}

/// TS `activateTimer`: a finished timer starts over.
pub fn activate(name: &str) -> bool {
    with_timer(name, "update", |timer| { if timer.time == 0 { timer.time = timer.default_time; } timer.active = true; true })
}

/// TS `setTimerTime`: the time and the default time, without telling the overlay.
pub fn set_time(name: &str, seconds: i64) -> bool {
    let mut timers = timers();
    let Some(timer) = timers.iter_mut().find(|timer| timer.name == name) else { return false };
    timer.time = seconds;
    timer.default_time = seconds;
    true
}

/// TS `registerTimerCallback`.
pub fn set_callback(name: &str, callback: Option<Callback>) -> bool {
    let mut timers = timers();
    let Some(timer) = timers.iter_mut().find(|timer| timer.name == name) else { return false };
    timer.callback = callback;
    true
}

/// TS `deactivateTimer`: the same as stopping it.
pub fn deactivate(name: &str) -> bool { stop(name) }

fn pause(name: &str) -> bool { with_timer(name, "pause", |timer| { timer.active = false; true }) }

fn stop(name: &str) -> bool {
    with_timer(name, "stop", |timer| { timer.time = timer.default_time; timer.progress = 0.0; timer.active = false; true })
}

pub struct TimerMacroTask;
impl MacroTask for TimerMacroTask {
    fn channel(&self) -> &'static str { "timer" }
    fn handle<'a>(&'a self, method: &'a str, data: Value, _variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            log::regular(&format!("trigger timer: {method}"));
            let name = name_of(&data);
            let (ok, problem) = match method {
                "start" => (start(&data), "timer start requires valid name and time"),
                "add_time" => (add_time(&name, &data), "timer add_time requires an existing timer and valid time"),
                "reduce_time" => (reduce_time(&name, &data), "timer reduce_time requires an existing timer and valid time"),
                "pause" => (pause(&name), "timer pause requires an existing timer name"),
                "stop" => (stop(&name), "timer stop requires an existing timer name"),
                other => { log::warn(&format!("invalid timer method: {other}")); return Ok(()); }
            };
            if !ok { log::warn(problem); }
            Ok(())
        })
    }
}

pub fn register_task() {
    macros::register_task(TimerMacroTask);
    macros::context::register("timers", |_| template_timers());
}

pub fn register_apis() -> Result<(), String> {
    register(FnApi::post("timer", "timer", |data| async move {
        let Some(state) = data.get("state").filter(|state| js::truthy(state)).map(js::to_string) else { return api_error("missing state") };
        let timer_data = data.get("data").filter(|d| !d.is_null()).cloned().unwrap_or_else(|| json!({}));
        let name = name_of(&timer_data);
        log::regular(&format!("{state} timer {name}"));
        let (ok, problem) = match state.as_str() {
            "start" => (start(&timer_data), "timer start requires valid name and time"),
            "add_time" => (add_time(&name, &timer_data), "timer add_time requires an existing timer and valid time"),
            "reduce_time" => (reduce_time(&name, &timer_data), "timer reduce_time requires an existing timer and valid time"),
            "pause" => (pause(&name), "timer pause requires an existing timer name"),
            "stop" => (stop(&name), "timer stop requires an existing timer name"),
            _ => return api_error("invalid state"),
        };
        if ok { json!({"status": "okay"}) } else { api_error(problem) }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timer(name: &str, time: i64) -> Timer { Timer { name: name.into(), time, default_time: time, active: true, progress: 0.0, end: "blink".into(), finished_macro: None, callback: None } }

    #[test]
    fn seconds_of_a_duration() {
        assert_eq!(seconds(&json!({"time": 5})), Some(5));
        assert_eq!(seconds(&json!({"time": "2", "unit": "minutes"})), Some(120));
        assert_eq!(seconds(&json!({"time": 1500, "unit": "milliseconds"})), Some(2));
        assert_eq!(seconds(&json!({"time": 1, "unit": "days"})), None);
        assert_eq!(seconds(&json!({"unit": "seconds"})), None);
    }

    #[test]
    fn progress_is_the_elapsed_share() {
        assert_eq!(progress(10, 10), 0.0);
        assert_eq!(progress(0, 10), 100.0);
        assert_eq!(progress(1, 3), 66.667);
        assert_eq!(progress(5, 0), 100.0);
        assert_eq!(progress(20, 10), 0.0);
    }

    #[test]
    fn ticking_counts_down_and_finishes_once() {
        let mut list = vec![timer("t", 1), Timer { active: false, ..timer("idle", 5) }];
        list[0].finished_macro = Some("done".into());
        let (notes, finished, _) = tick(&mut list);
        assert_eq!((notes.len(), notes[0]["action"].clone(), notes[0]["time"].clone(), list[0].time), (1, json!("update"), json!(1), 0));
        assert!(finished.is_empty());
        let (notes, finished, _) = tick(&mut list);
        assert_eq!((notes[0]["action"].clone(), notes[0]["progress"].clone(), list[0].active), (json!("finish"), json!(100), false));
        assert_eq!(finished[0].0, "done");
        assert_eq!(finished[0].1["timer"]["name"], "t");
        assert!(tick(&mut list).0.is_empty());
    }

    #[test]
    fn macros_can_check_a_timer_by_name() {
        register_task();
        let check = |expression: &str| {
            let variables = Value::Object(macros::context::template_variables(&Value::Null));
            macros::condition::evaluate(&macros::template::interpolate_value(&json!(expression), &variables), &variables)
        };
        let last_seconds = "${timers.template_root.active} === true && ${timers.template_root.time} < 30 && ${timers.template_root.time} > 0";
        assert!(!check(last_seconds), "an unknown timer");
        assert!(start(&json!({"name": "template_root", "time": 45})));
        assert!(!check(last_seconds) && check("${timers.template_root.time} === 45"));
        assert!(reduce_time("template_root", &json!({"time": 16})));
        assert!(check(last_seconds));
        assert!(stop("template_root"));
        assert!(!check(last_seconds) && check("${timers.template_root.active} !== true"));
        assert!(template_timers()["template_root"].get("action").is_none());
    }

    #[test]
    fn payload_key_order_matches_ts() {
        let mut with_macro = timer("t", 3);
        with_macro.finished_macro = Some("m".into());
        let keys: Vec<_> = with_macro.payload("start").as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["name", "time", "defaultTime", "active", "progress", "end", "finished_macro", "action"]);
        assert!(timer("t", 3).payload("start").get("finished_macro").is_none());
    }

    #[test]
    fn lifecycle() {
        let name = "lifecycle_timer";
        assert!(!add_time(name, &json!({"time": 5})));
        assert!(start(&json!({"name": name, "time": 10, "end": "fade"})));
        assert!(!start(&json!({"name": "", "time": 10})));
        assert!(!start(&json!({"name": name, "time": 0})));
        assert!(add_time(name, &json!({"time": 5})));
        assert!(reduce_time(name, &json!({"time": 20})));
        assert!(pause(name));
        assert!(stop(name));
        let kept = timers().iter().find(|t| t.name == name).map(|t| (t.time, t.default_time, t.active, t.end.clone())).unwrap();
        assert_eq!(kept, (0, 0, false, "fade".to_owned()));
    }
}
