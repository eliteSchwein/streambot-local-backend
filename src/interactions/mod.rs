//! Interactions: serialized execution of commands, events, channel points and
//! API triggers (TS InteractionHelper + api/Interactions/*).
//!
//! Not ported: `getCurrentInteractionUuid` (an AsyncLocalStorage context). The uuid
//! is passed explicitly: the executing closure receives its `Interaction`, and
//! macros get it as the `eventUuid`/`interactionUuid` variables.
pub mod queue;

use crate::{abstracts::api::{api_error, FnApi}, internal::runtime, server::{apis::register, registry}};
use queue::{Enqueue, Interaction, Out, Queue, Source};
use futures_util::FutureExt;
use serde_json::{json, Map, Value};
use std::{future::Future, panic::AssertUnwindSafe, sync::{Mutex, MutexGuard, OnceLock}, time::Duration};

static QUEUE: OnceLock<Mutex<Queue>> = OnceLock::new();

fn now() -> i64 { chrono::Utc::now().timestamp_millis() }

fn lock() -> MutexGuard<'static, Queue> {
    QUEUE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// Sends what the state change produced. Called with the lock held so
/// notifications stay in order across threads (the registry never blocks).
fn flush(queue: &mut Queue) {
    for out in std::mem::take(&mut queue.outbox) {
        match out {
            Out::Interaction(action, interaction) => registry::notify("notify_interaction", json!({
                "action": action.as_str(),
                "interaction": interaction,
            })),
            Out::Queue(items) => registry::notify("notify_interaction_queue", serde_json::to_value(items).unwrap_or(Value::Null)),
        }
    }
}

/// Runs `change` under the lock, publishes its notifications, then starts the
/// next interaction if the change freed the slot.
fn with_queue<R>(change: impl FnOnce(&mut Queue, i64) -> R) -> R {
    let (result, next) = {
        let mut queue = lock();
        let now = now();
        let result = change(&mut queue, now);
        let next = queue.start_next(now);
        flush(&mut queue);
        (result, next)
    };
    dispatch(next);
    result
}

// Not generic on purpose: `with_queue` -> spawned future -> `with_queue` would
// otherwise be an infinitely recursive type.
fn dispatch(next: Option<(Interaction, queue::Execute)>) {
    let Some((interaction, execute)) = next else { return };
    runtime::spawn(async move {
        let uuid = interaction.uuid.clone();
        // TS caught every throw. A panicking task must fail the interaction, not
        // leave the queue blocked forever.
        let result = match AssertUnwindSafe(async { execute(interaction).await }).catch_unwind().await {
            Ok(result) => result,
            Err(panic) => Err(anyhow::anyhow!("panicked: {}", panic_message(&panic))),
        };
        finish(&uuid, result);
    });
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> &str {
    panic.downcast_ref::<&str>().copied().or_else(|| panic.downcast_ref::<String>().map(String::as_str)).unwrap_or("unknown panic")
}

fn finish(uuid: &str, result: anyhow::Result<()>) {
    with_queue(|queue, now| queue.execution_done(uuid, result, now));
}

/// Starts the 250 ms ticker. Call once after the registry exists.
pub fn init() {
    with_queue(|queue, now| queue.tick(now));
    runtime::spawn(async {
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        loop {
            interval.tick().await;
            with_queue(|queue, now| queue.tick(now));
        }
    });
}

pub fn get_queue() -> Vec<Interaction> { lock().snapshot(now()) }

#[allow(dead_code)] // called by alerts/TTS once they are ported (PORT-LINK(overlay))
pub fn has_interaction(uuid: &str) -> bool { lock().has(uuid) }

pub struct Options<F> {
    /// Defaults to a new UUID. Events/commands pass their event uuid so alerts can find the interaction.
    pub uuid: Option<String>,
    pub name: String,
    pub source: Source,
    /// Seconds reserved for the alert this interaction will show; 0 when there is none.
    pub estimated_duration: f64,
    pub execute: F,
}

/// TS `enqueueInteraction`. `execute` runs when the interaction becomes active, on the main runtime.
pub fn enqueue<F, Fut>(options: Options<F>) -> Interaction
where
    F: FnOnce(Interaction) -> Fut + Send + 'static,
    Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    let execute = options.execute;
    let request = Enqueue {
        uuid: options.uuid.filter(|uuid| !uuid.is_empty()).unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
        name: options.name,
        source: options.source,
        estimated_duration: options.estimated_duration,
        execute: Box::new(move |interaction| Box::pin(execute(interaction))),
    };
    with_queue(|queue, now| queue.enqueue(request, now))
}

#[allow(dead_code)] // called by alerts/TTS once they are ported (PORT-LINK(overlay))
pub fn begin_work(uuid: &str, label: &str) -> bool { with_queue(|queue, now| queue.begin_work(uuid, label, now)) }
#[allow(dead_code)] // called by alerts/TTS once they are ported (PORT-LINK(overlay))
pub fn end_work(uuid: &str, label: &str) -> bool { with_queue(|queue, now| queue.end_work(uuid, label, now)) }
#[allow(dead_code)] // called by alerts/TTS once they are ported (PORT-LINK(overlay))
pub fn mark_alert_started(uuid: &str, remaining_seconds: f64, alert_uuid: Option<&str>) -> bool {
    with_queue(|queue, now| queue.mark_alert_started(uuid, remaining_seconds, alert_uuid, now))
}
#[allow(dead_code)] // called by alerts/TTS once they are ported (PORT-LINK(overlay))
pub fn extend(uuid: &str, seconds: f64, alert_uuid: Option<&str>) -> bool {
    with_queue(|queue, now| queue.extend(uuid, seconds, alert_uuid, now))
}
pub fn cancel(uuid: &str) -> bool { with_queue(|queue, now| queue.cancel(uuid, now)) }

fn text(data: &Value, key: &str) -> Option<String> {
    data.get(key).filter(|value| !value.is_null()).map(crate::macros::template::to_js_string)
}

pub fn register_apis() -> Result<(), String> {
    register(FnApi::get("interaction/list", "interaction_list", |_| async { json!({"interactions": get_queue()}) }))?;

    register(FnApi::post("interaction/remove", "remove_interaction", |data| async move {
        let uuid = ["uuid", "eventUuid", "event-uuid"].iter().find_map(|key| text(&data, key)).unwrap_or_default();
        let uuid = uuid.trim();
        if uuid.is_empty() { return api_error("missing uuid"); }
        crate::overlay::alerts::remove_by_event_uuid(uuid);
        json!({"removed": cancel(uuid)})
    }))?;

    register(FnApi::post("interaction", "trigger_interaction", |data| async move {
        let macro_name = text(&data, "macro").unwrap_or_default().trim().to_owned();
        let asset = text(&data, "asset").unwrap_or_default().trim().to_owned();
        if macro_name.is_empty() && asset.is_empty() { return api_error("missing macro or asset"); }
        if !macro_name.is_empty() && crate::macros::store::get_or_load(&macro_name).await.is_none() {
            return api_error("macro not found");
        }
        let asset_config = if asset.is_empty() { None } else { crate::overlay::assets::get(&asset).await };
        if !asset.is_empty() && asset_config.is_none() { return api_error("asset not found"); }

        let variables = match data.get("variables") { Some(Value::Object(map)) => map.clone(), _ => Map::new() };
        let name = text(&data, "name").unwrap_or_else(|| match (macro_name.is_empty(), asset.is_empty()) {
            (false, false) => format!("API: {macro_name} + {asset}"),
            (false, true) => format!("API Macro: {macro_name}"),
            _ => format!("API Asset: {asset}"),
        });
        let estimated_duration = match &asset_config {
            Some(config) if macro_name.is_empty() => Some(config.get("duration").filter(|d| !d.is_null()).map_or(15.0, crate::macros::js::to_number)).filter(|d| d.is_finite()).unwrap_or(0.0),
            _ => 0.0,
        };
        let interaction = enqueue(Options {
            uuid: None,
            name,
            source: Source::Api,
            estimated_duration,
            execute: move |current: Interaction| async move {
                let mut variables = variables;
                variables.insert("eventUuid".into(), Value::String(current.uuid.clone()));
                variables.insert("interactionUuid".into(), Value::String(current.uuid.clone()));
                if let Some(Value::Object(config)) = asset_config {
                    let mut alert = config;
                    alert.insert("asset".into(), Value::String(asset));
                    alert.insert("variables".into(), Value::Object(variables.clone()));
                    alert.insert("interaction_uuid".into(), Value::String(current.uuid.clone()));
                    alert.insert("event-uuid".into(), Value::String(current.uuid));
                    crate::overlay::alerts::add(alert);
                }
                if !macro_name.is_empty() { crate::macros::trigger(&macro_name, variables).await; }
                Ok(())
            },
        });
        json!({"interaction": interaction})
    }))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn panicking_execute_fails_the_interaction_and_frees_the_queue() {
        let options = |name: &str, panics: bool| Options {
            uuid: Some(name.to_owned()), name: name.to_owned(), source: Source::Other, estimated_duration: 0.0,
            execute: move |_| async move { if panics { panic!("task exploded"); } Ok(()) },
        };
        enqueue(options("boom", true));
        enqueue(options("after", false));
        for _ in 0..100 {
            if get_queue().is_empty() { return; }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("queue stayed blocked: {:?}", get_queue().iter().map(|i| (&i.name, i.state)).collect::<Vec<_>>());
    }
}
