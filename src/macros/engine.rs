//! Macro execution (TS MacroHelper `triggerMacro`).
use super::{condition, context, store, template::{get_nested, interpolate_value}};
use crate::{abstracts::macro_task::{MacroTask, Variables}, internal::log};
use futures_util::future::{join_all, BoxFuture};
use serde_json::{Map, Value};
use std::{collections::{HashMap, HashSet}, sync::{Arc, Mutex, OnceLock, RwLock}};

static TASKS: OnceLock<RwLock<HashMap<&'static str, Arc<dyn MacroTask>>>> = OnceLock::new();
static CANCELLED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
static ENRICHER: OnceLock<Enricher> = OnceLock::new();

/// Adds data to the variables before a run, e.g. `${user}` Twitch details.
/// Receives the variables and the raw task list so it can skip unused lookups.
pub type Enricher = Box<dyn Fn(Map<String, Value>, Arc<Vec<Value>>) -> BoxFuture<'static, Map<String, Value>> + Send + Sync>;

fn tasks() -> &'static RwLock<HashMap<&'static str, Arc<dyn MacroTask>>> { TASKS.get_or_init(Default::default) }
fn cancelled() -> &'static Mutex<HashSet<String>> { CANCELLED.get_or_init(Default::default) }

/// Registers a task channel; a later registration of the same channel replaces it.
pub fn register_task(task: impl MacroTask) {
    tasks().write().unwrap_or_else(|e| e.into_inner()).insert(task.channel(), Arc::new(task));
}

pub fn set_enricher(enricher: Enricher) {
    if ENRICHER.set(enricher).is_err() { log::warn("macro variable enricher already set"); }
}

pub fn cancel_event(event_uuid: &str) {
    if event_uuid.is_empty() { return; }
    cancelled().lock().unwrap_or_else(|e| e.into_inner()).insert(event_uuid.to_owned());
}

pub fn clear_cancelled_event(event_uuid: &str) {
    cancelled().lock().unwrap_or_else(|e| e.into_inner()).remove(event_uuid);
}

fn is_cancelled(variables: &Variables) -> bool {
    let Some(Value::String(uuid)) = variables.get("eventUuid") else { return false };
    cancelled().lock().unwrap_or_else(|e| e.into_inner()).contains(&uuid)
}

/// Fire-and-forget on the main runtime.
pub fn spawn_trigger(name: impl Into<String>, variables: Map<String, Value>) {
    let name = name.into();
    crate::internal::runtime::spawn(async move { trigger(&name, variables).await; });
}

/// Runs a macro. Returns false if it does not exist or was cancelled.
pub fn trigger(name: &str, variables: Map<String, Value>) -> BoxFuture<'_, bool> {
    Box::pin(async move {
        let Some(macro_config) = store::get_or_load(name).await else { return false };
        let tasks: Arc<Vec<Value>> = Arc::new(macro_config.get("tasks").and_then(Value::as_array).cloned().unwrap_or_default());

        let mut merged = context::template_variables(&Value::Null);
        merged.extend(crate::variables::cached());
        merged.extend(variables);
        if let Some(enricher) = ENRICHER.get() {
            merged = enricher(merged, tasks.clone()).await;
        }
        log::notice(&format!("trigger {} tasks from {name} macro", tasks.len()));
        run_tasks(name, &tasks, Variables::new(merged)).await
    })
}

#[derive(Debug)]
enum Block {
    Condition { active: bool, branch_taken: bool },
    Switch {
        active: bool, parent_active: bool, input: Value, random: bool,
        random_ordinals: HashMap<usize, usize>, random_index: Option<usize>,
        matched: bool, finished: bool, case_body_started: bool,
    },
    Loop { active: bool, key: String, values: Vec<Value>, index: usize, start: usize },
}

impl Block {
    fn active(&self) -> bool {
        match self { Block::Condition { active, .. } | Block::Switch { active, .. } | Block::Loop { active, .. } => *active }
    }
}

fn should_execute(stack: &[Block]) -> bool { stack.iter().all(Block::active) }
fn parents_execute(stack: &[Block]) -> bool { stack.len() < 2 || should_execute(&stack[..stack.len() - 1]) }

fn str_field<'a>(task: &'a Value, key: &str) -> &'a str { task.get(key).and_then(Value::as_str).unwrap_or("") }

/// `data.<key> ?? task.<key>`
fn data_or_task<'a>(task: &'a Value, key: &str) -> Option<&'a Value> {
    task.get("data").and_then(|data| data.get(key)).filter(|v| !v.is_null())
        .or_else(|| task.get(key).filter(|v| !v.is_null()))
}

fn is_primitive(value: &Value) -> bool { matches!(value, Value::String(_) | Value::Number(_) | Value::Bool(_)) }

fn primitive_string(value: &Value) -> String {
    match value { Value::String(text) => text.trim().to_owned(), other => super::template::to_js_string(other).trim().to_owned() }
}

/// `${var}` keeps its type while YAML case inputs are usually strings.
fn switch_values_match(input: &Value, case_input: &Value) -> bool {
    if input == case_input { return true; }
    is_primitive(input) && is_primitive(case_input) && primitive_string(input) == primitive_string(case_input)
}

fn to_number(value: &Value) -> f64 {
    match value {
        Value::Number(number) => number.as_f64().unwrap_or(f64::NAN),
        Value::String(text) if text.trim().is_empty() => 0.0,
        Value::String(text) => text.trim().parse().unwrap_or(f64::NAN),
        Value::Bool(flag) => if *flag { 1.0 } else { 0.0 },
        Value::Null => 0.0,
        _ => f64::NAN,
    }
}

/// Case candidates of a random switch. Consecutive case markers without a body
/// share one candidate. Returns task index -> ordinal plus candidate weights.
fn random_switch_candidates(tasks: &[Value], switch_index: usize, variables: &Value) -> (HashMap<usize, usize>, Vec<f64>) {
    let mut ordinals = HashMap::new();
    let mut weights = Vec::new();
    let mut depth = 0usize;
    for (index, task) in tasks.iter().enumerate().skip(switch_index + 1) {
        if str_field(task, "channel") != "switch" { continue; }
        match str_field(task, "method") {
            "switch" => { depth += 1; continue; }
            "end_switch" => { if depth == 0 { break; } depth -= 1; continue; }
            "case" if depth == 0 => {}
            _ => continue,
        }
        if let Some(previous) = index.checked_sub(1).and_then(|i| ordinals.get(&i).copied()) {
            ordinals.insert(index, previous);
            continue;
        }
        let raw = data_or_task(task, "weight").map(|weight| interpolate_value(weight, variables));
        let weight = match raw {
            None | Some(Value::Null) => 1.0,
            Some(Value::String(text)) if text.is_empty() => 1.0,
            Some(value) => to_number(&value),
        };
        ordinals.insert(index, weights.len());
        weights.push(if weight.is_finite() && weight > 0.0 { weight } else { 0.0 });
    }
    (ordinals, weights)
}

fn pick_weighted(weights: &[f64]) -> Option<usize> {
    let total: f64 = weights.iter().sum();
    if total <= 0.0 { return None; }
    let mut roll = rand::random::<f64>() * total;
    for (index, weight) in weights.iter().enumerate() {
        if *weight <= 0.0 { continue; }
        roll -= weight;
        if roll < 0.0 { return Some(index); }
    }
    weights.iter().rposition(|weight| *weight > 0.0)
}

fn numeric_loop_values(data: &Value) -> Vec<Value> {
    let from = to_number(&data["from"]);
    let to = to_number(&data["to"]);
    if !from.is_finite() || !to.is_finite() {
        log::warn("loop for requires numeric from and to");
        return Vec::new();
    }
    let requested = data.get("step").filter(|v| !v.is_null()).map(to_number);
    let step = match requested { Some(step) if step.is_finite() && step != 0.0 => step, _ => if from <= to { 1.0 } else { -1.0 } };
    if (from < to && step < 0.0) || (from > to && step > 0.0) {
        log::warn(&format!("loop for step does not move from {from} to {to}"));
        return Vec::new();
    }
    let mut values = Vec::new();
    let mut value = from;
    // Bound runaway loops; the TS version had no limit but would hang the backend.
    while (if step > 0.0 { value <= to } else { value >= to }) && values.len() < 100_000 {
        values.push(if value.fract() == 0.0 && value.abs() < 9e15 { Value::from(value as i64) }
            else { serde_json::Number::from_f64(value).map(Value::Number).unwrap_or(Value::Null) });
        value += step;
    }
    values
}

fn normalize_loop_values(value: &Value) -> Vec<Value> {
    match value {
        Value::Array(list) => list.clone(),
        Value::Object(map) => map.values().cloned().collect(),
        Value::String(text) if !text.trim().is_empty() => match serde_json::from_str::<Value>(text) {
            Ok(Value::Array(list)) => list,
            Ok(Value::Object(map)) => map.into_values().collect(),
            Ok(_) => Vec::new(),
            Err(_) => text.split(',').map(str::trim).filter(|item| !item.is_empty()).map(|item| Value::String(item.into())).collect(),
        },
        _ => Vec::new(),
    }
}

fn loop_values(data: &Value, variables: &Value) -> Vec<Value> {
    if data.get("from").is_some() && data.get("to").is_some() { return numeric_loop_values(data); }
    if let Some(source) = data.get("data").filter(|v| !v.is_null()) {
        let resolved = match source {
            Value::String(path) => get_nested(variables, path).cloned().filter(|v| !v.is_null()).unwrap_or_else(|| source.clone()),
            other => other.clone(),
        };
        return normalize_loop_values(&resolved);
    }
    data.get("values").map(normalize_loop_values).unwrap_or_default()
}

async fn run_tasks(name: &str, tasks: &[Value], variables: Variables) -> bool {
    let mut stack: Vec<Block> = Vec::new();
    let mut task_index = 0usize;
    while task_index < tasks.len() {
        let current = task_index;
        task_index += 1;
        if is_cancelled(&variables) {
            log::warn(&format!("macro {name} cancelled for event {}", variables.get("eventUuid").unwrap_or_default()));
            return false;
        }
        let snapshot = variables.to_value();
        let task = interpolate_value(&tasks[current], &snapshot);
        let channel = str_field(&task, "channel");
        let method = str_field(&task, "method");

        if channel != "switch" {
            if let Some(Block::Switch { case_body_started, .. }) = stack.iter_mut().rev().find(|b| matches!(b, Block::Switch { active: true, .. })) {
                *case_body_started = true;
            }
        }

        match (channel, method) {
            ("condition", "if") => {
                let active = should_execute(&stack) && condition::evaluate(task.get("check").unwrap_or(&Value::Null), &snapshot);
                stack.push(Block::Condition { active, branch_taken: active });
                continue;
            }
            ("condition", "else_if") => {
                let parent_active = parents_execute(&stack);
                if let Some(Block::Condition { active, branch_taken }) = stack.last_mut() {
                    if !parent_active || *branch_taken {
                        *active = false;
                    } else {
                        *active = condition::evaluate(task.get("check").unwrap_or(&Value::Null), &snapshot);
                        *branch_taken = *active;
                    }
                }
                continue;
            }
            ("condition", "else") => {
                let parent_active = parents_execute(&stack);
                if let Some(Block::Condition { active, branch_taken }) = stack.last_mut() {
                    *active = parent_active && !*branch_taken;
                    *branch_taken = true;
                }
                continue;
            }
            ("condition", "end_if") => { stack.pop(); continue; }
            ("condition", "end_macro") => {
                if should_execute(&stack) { return true; }
                continue;
            }
            ("switch", _) => {
                if method == "switch" {
                    if let Some(Block::Switch { case_body_started, .. }) = stack.iter_mut().rev().find(|b| matches!(b, Block::Switch { active: true, .. })) {
                        *case_body_started = true;
                    }
                }
                log::regular(&format!("switch: {method}"));
                handle_switch(method, &task, current, tasks, &snapshot, &mut stack);
                continue;
            }
            ("loop", _) => {
                log::regular(&format!("loop: {method}"));
                if let Some(next) = handle_loop(method, &task, current, &variables, &mut stack) {
                    task_index = next;
                }
                continue;
            }
            _ => {}
        }

        if !should_execute(&stack) { continue; }
        if let Err(error) = execute_task(task, &variables).await {
            log::warn(&format!("task failed: {error:#}"));
        }
    }
    true
}

fn handle_switch(method: &str, task: &Value, index: usize, tasks: &[Value], variables: &Value, stack: &mut Vec<Block>) {
    match method {
        "switch" => {
            let parent_active = should_execute(stack);
            let input = data_or_task(task, "input").cloned().unwrap_or(Value::Null);
            let random = matches!(task.get("data").and_then(|d| d.get("random")), Some(Value::Bool(true)))
                || task.get("data").and_then(|d| d.get("random")).and_then(Value::as_str) == Some("true");
            let (mut random_ordinals, mut random_index) = (HashMap::new(), None);
            if random && parent_active {
                let (ordinals, weights) = random_switch_candidates(tasks, index, variables);
                random_index = pick_weighted(&weights);
                match random_index {
                    Some(picked) => log::regular(&format!("random switch picked case {}/{}", picked + 1, weights.len())),
                    None => log::regular("random switch has no selectable case"),
                }
                random_ordinals = ordinals;
            }
            stack.push(Block::Switch {
                active: false, parent_active, input, random, random_ordinals, random_index,
                matched: false, finished: false, case_body_started: false,
            });
        }
        "case" | "default" => {
            let Some(Block::Switch { active, parent_active, input, random, random_ordinals, random_index, matched, finished, case_body_started }) = stack.last_mut() else { return };
            if !*parent_active || *finished {
                *active = false;
                *case_body_started = false;
                return;
            }
            // Automatic break once a matched case had a body; empty consecutive
            // cases fall through and share the next body.
            if *active && *case_body_started {
                *active = false;
                *finished = true;
                *case_body_started = false;
                return;
            }
            if *active {
                *case_body_started = false;
                return;
            }
            if method == "default" {
                *active = !*matched;
                *matched = *matched || *active;
                *case_body_started = false;
                return;
            }
            if *matched {
                *active = false;
                *case_body_started = false;
                return;
            }
            let hit = if *random {
                random_index.is_some() && random_ordinals.get(&index) == random_index.as_ref()
            } else {
                switch_values_match(input, data_or_task(task, "input").unwrap_or(&Value::Null))
            };
            *active = hit;
            *matched = hit;
            *case_body_started = false;
        }
        "break" => {
            if !should_execute(stack) { return; }
            if let Some(Block::Switch { active, finished, .. }) = stack.iter_mut().rev().find(|b| matches!(b, Block::Switch { .. })) {
                *active = false;
                *finished = true;
            }
        }
        "end_switch" => {
            if matches!(stack.last(), Some(Block::Switch { .. })) { stack.pop(); }
        }
        _ => {}
    }
}

/// Returns the next task index when the loop jumps back.
fn handle_loop(method: &str, task: &Value, index: usize, variables: &Variables, stack: &mut Vec<Block>) -> Option<usize> {
    match method {
        "for" => {
            let parent_active = should_execute(stack);
            let data = task.get("data").cloned().unwrap_or(Value::Object(Map::new()));
            let key = data.get("key").or_else(|| data.get("variable")).and_then(Value::as_str).unwrap_or("item").to_owned();
            let values = if parent_active { loop_values(&data, &variables.to_value()) } else { Vec::new() };
            let active = parent_active && !values.is_empty();
            if active { variables.set(key.clone(), values[0].clone()); }
            stack.push(Block::Loop { active, key, values, index: 0, start: index });
            None
        }
        "end_for" => {
            let Some(Block::Loop { key, values, index: position, start, .. }) = stack.last_mut() else { return None };
            *position += 1;
            if *position < values.len() {
                variables.set(key.clone(), values[*position].clone());
                // Resume right after the `for` marker.
                Some(*start + 1)
            } else {
                stack.pop();
                None
            }
        }
        "break" | "continue" => {
            if !should_execute(stack) { return None; }
            let Some(Block::Loop { active, key, values, index: position, start }) = stack.iter_mut().rev().find(|b| matches!(b, Block::Loop { .. })) else { return None };
            if method == "break" {
                *position = values.len();
                *active = false;
                return None;
            }
            *position += 1;
            if *position < values.len() {
                variables.set(key.clone(), values[*position].clone());
                Some(*start + 1)
            } else {
                *position = values.len();
                *active = false;
                None
            }
        }
        _ => None,
    }
}

fn execute_task<'a>(task: Value, variables: &'a Variables) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
        let channel = str_field(&task, "channel").to_owned();
        let method = str_field(&task, "method").to_owned();

        if channel == "function" && method == "parallel" {
            let branches = task.get("data").and_then(|d| d.get("tasks")).and_then(Value::as_array).cloned().unwrap_or_default();
            log::regular(&format!("trigger function: parallel ({} tasks)", branches.len()));
            let runs = branches.into_iter().map(|branch| async move {
                if is_cancelled(variables) { return; }
                let branch = interpolate_value(&branch, &variables.to_value());
                if let Err(error) = execute_task(branch, variables).await {
                    log::warn(&format!("parallel task failed: {error:#}"));
                }
            });
            join_all(runs).await;
            return Ok(());
        }

        let handler = tasks().read().unwrap_or_else(|e| e.into_inner()).get(channel.as_str()).cloned();
        let Some(handler) = handler else {
            log::warn(&format!("Task for the Channel {channel} is invalid!"));
            return Ok(());
        };
        let mut data = match task.get("data") {
            Some(data) if !data.is_null() => data.clone(),
            _ => task.clone(),
        };
        if let (Some(endpoint), Value::Object(map)) = (task.get("endpoint"), &mut data) {
            map.insert("endpoint".into(), endpoint.clone());
        }
        handler.handle(&method, data, variables).await
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abstracts::macro_task::TaskFuture;
    use serde_json::json;

    /// Appends `method` of every executed `record` task to the run's `__log`
    /// variable (per run, so parallel tests do not share state).
    struct Recorder;
    impl MacroTask for Recorder {
        fn channel(&self) -> &'static str { "record" }
        fn handle<'a>(&'a self, method: &'a str, _data: Value, variables: &'a Variables) -> TaskFuture<'a> {
            Box::pin(async move {
                variables.with(|vars| {
                    let log = vars.entry("__log").or_insert_with(|| json!([]));
                    log.as_array_mut().unwrap().push(json!(method));
                });
                Ok(())
            })
        }
    }

    async fn run(tasks: Value, vars: Value) -> Vec<String> {
        register_task(Recorder);
        let tasks = tasks.as_array().unwrap().clone();
        let Value::Object(vars) = vars else { panic!() };
        let variables = Variables::new(vars);
        run_tasks("test", &tasks, variables.clone()).await;
        serde_json::from_value(variables.get("__log").unwrap_or(json!([]))).unwrap()
    }

    fn rec(name: &str) -> Value { json!({"channel": "record", "method": name}) }

    #[tokio::test]
    async fn if_else_chain() {
        let tasks = json!([
            {"channel": "condition", "method": "if", "check": "${n} > 5"}, rec("big"),
            {"channel": "condition", "method": "else_if", "check": "${n} > 1"}, rec("mid"),
            {"channel": "condition", "method": "else"}, rec("small"),
            {"channel": "condition", "method": "end_if"}, rec("after"),
        ]);
        assert_eq!(run(tasks.clone(), json!({"n": 3})).await, ["mid", "after"]);
        assert_eq!(run(tasks.clone(), json!({"n": 9})).await, ["big", "after"]);
        assert_eq!(run(tasks, json!({"n": 0})).await, ["small", "after"]);
    }

    #[tokio::test]
    async fn nested_if_inside_false_branch() {
        let tasks = json!([
            {"channel": "condition", "method": "if", "check": "false"},
            {"channel": "condition", "method": "if", "check": "true"}, rec("inner"),
            {"channel": "condition", "method": "else"}, rec("inner-else"),
            {"channel": "condition", "method": "end_if"},
            {"channel": "condition", "method": "end_if"}, rec("done"),
        ]);
        assert_eq!(run(tasks, json!({})).await, ["done"]);
    }

    #[tokio::test]
    async fn switch_with_fallthrough_and_default() {
        let tasks = json!([
            {"channel": "switch", "method": "switch", "data": {"input": "${v}"}},
            {"channel": "switch", "method": "case", "data": {"input": "a"}},
            {"channel": "switch", "method": "case", "data": {"input": "b"}}, rec("ab"),
            {"channel": "switch", "method": "case", "data": {"input": "3"}}, rec("three"),
            {"channel": "switch", "method": "default"}, rec("default"),
            {"channel": "switch", "method": "end_switch"}, rec("end"),
        ]);
        assert_eq!(run(tasks.clone(), json!({"v": "a"})).await, ["ab", "end"]);
        assert_eq!(run(tasks.clone(), json!({"v": "b"})).await, ["ab", "end"]);
        assert_eq!(run(tasks.clone(), json!({"v": 3})).await, ["three", "end"]);
        assert_eq!(run(tasks, json!({"v": "z"})).await, ["default", "end"]);
    }

    #[tokio::test]
    async fn random_switch_picks_exactly_one() {
        let tasks = json!([
            {"channel": "switch", "method": "switch", "data": {"random": true}},
            {"channel": "switch", "method": "case", "data": {"weight": 1}}, rec("a"),
            {"channel": "switch", "method": "case", "data": {"weight": 0}}, rec("never"),
            {"channel": "switch", "method": "case"}, rec("c"),
            {"channel": "switch", "method": "end_switch"},
        ]);
        for _ in 0..20 {
            let result = run(tasks.clone(), json!({})).await;
            assert_eq!(result.len(), 1);
            assert_ne!(result[0], "never");
        }
    }

    #[tokio::test]
    async fn loops_with_break_and_continue() {
        let tasks = json!([
            {"channel": "loop", "method": "for", "data": {"from": 1, "to": 5, "key": "i"}},
            {"channel": "condition", "method": "if", "check": "${i} === 2"},
            {"channel": "loop", "method": "continue"},
            {"channel": "condition", "method": "end_if"},
            {"channel": "condition", "method": "if", "check": "${i} === 4"},
            {"channel": "loop", "method": "break"},
            {"channel": "condition", "method": "end_if"},
            {"channel": "record", "method": "i=${i}"},
            {"channel": "loop", "method": "end_for"},
            rec("done"),
        ]);
        assert_eq!(run(tasks, json!({})).await, ["i=1", "i=3", "done"]);
    }

    #[tokio::test]
    async fn loop_over_variable_list() {
        let tasks = json!([
            {"channel": "loop", "method": "for", "data": {"data": "names"}},
            {"channel": "record", "method": "${item}"},
            {"channel": "loop", "method": "end_for"},
        ]);
        assert_eq!(run(tasks, json!({"names": ["x", "y"]})).await, ["x", "y"]);
    }

    #[tokio::test]
    async fn end_macro_stops() {
        let tasks = json!([rec("a"), {"channel": "condition", "method": "end_macro"}, rec("b")]);
        assert_eq!(run(tasks, json!({})).await, ["a"]);
    }

    #[test]
    fn weighted_pick() {
        assert_eq!(pick_weighted(&[0.0, 0.0]), None);
        assert_eq!(pick_weighted(&[0.0, 2.0]), Some(1));
    }
}
