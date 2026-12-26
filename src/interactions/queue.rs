//! Interaction queue state machine (TS InteractionHelper).
//!
//! Interactions (a command, event, channel point or API call) run one at a time.
//! One stays active until its work has finished *and* the time reserved for its
//! alerts has elapsed. This module is pure: the clock is passed in and
//! notifications are collected in `outbox`, so the behaviour is unit-testable.
use crate::database::users::UserIdentity;
use chrono::DateTime;
use serde::{Deserialize, Serialize};
use std::{collections::VecDeque, future::Future, pin::Pin};

pub type Execute = Box<dyn FnOnce(Interaction) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> + Send>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source { Command, Event, ChannelPoint, Api }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State { Queued, Active, Finished, Cancelled, Failed }

/// What panels see. Optional fields are omitted when unset, like `undefined` in TS.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Interaction {
    pub uuid: String,
    pub name: String,
    pub source: Source,
    pub state: State,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    pub duration: f64,
    pub eta: Option<String>,
    pub eta_seconds: i64,
    pub alert_count: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Who started it. Only for the interaction log.
    #[serde(skip)]
    pub user: Option<Box<UserIdentity>>,
}

/// `notify_interaction` action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action { Queued, Start, Update, Finish, Cancel, Failed }

impl Action {
    pub fn is_end(self) -> bool { matches!(self, Action::Finish | Action::Cancel | Action::Failed) }

    pub fn as_str(self) -> &'static str {
        match self {
            Action::Queued => "queued", Action::Start => "start", Action::Update => "update",
            Action::Finish => "finish", Action::Cancel => "cancel", Action::Failed => "failed",
        }
    }
}

/// A notification produced by a state change, in the order TS sent them.
#[derive(Debug, Clone, PartialEq)]
pub enum Out {
    /// `notify_interaction` (one-shot event)
    Interaction(Action, Interaction),
    /// `notify_interaction_queue` (full state)
    Queue(Vec<Interaction>),
}

struct Item {
    uuid: String,
    name: String,
    source: Source,
    state: State,
    created_at_ms: i64,
    started_at_ms: Option<i64>,
    finished_at_ms: Option<i64>,
    duration: f64,
    alert_count: u32,
    error: Option<String>,
    user: Option<Box<UserIdentity>>,
    hold_until_ms: i64,
    execution_finished: bool,
    alert_timing_started: bool,
    pending_work: u32,
    execute: Option<Execute>,
}

pub fn iso(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms).map(|time| time.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()).unwrap_or_default()
}

fn seconds(value: f64) -> f64 { if value.is_finite() { value.max(0.0) } else { 0.0 } }

impl Item {
    /// TS `publicInteraction`. `queued_eta` is the cumulative estimate for queued items.
    fn public(&self, now: i64, queued_eta: i64) -> Interaction {
        let eta_seconds = if self.state == State::Active {
            // The reservation for a not yet shown alert must not look like progress:
            // keep the full estimate until the first alert is actually visible.
            if !self.alert_timing_started && self.duration > 0.0 {
                self.duration.ceil().max(0.0) as i64
            } else {
                ((self.hold_until_ms - now) as f64 / 1000.0).floor().max(0.0) as i64
            }
        } else {
            queued_eta
        };
        Interaction {
            uuid: self.uuid.clone(),
            name: self.name.clone(),
            source: self.source,
            state: self.state,
            created_at: iso(self.created_at_ms),
            started_at: self.started_at_ms.map(iso),
            finished_at: self.finished_at_ms.map(iso),
            duration: self.duration,
            eta: (eta_seconds > 0).then(|| iso(now + eta_seconds * 1000)),
            eta_seconds,
            alert_count: self.alert_count,
            error: self.error.clone(),
            user: self.user.clone(),
        }
    }

    /// Execution done, alert time shown (or none reserved), hold elapsed, no work pending.
    fn complete(&self, now: i64) -> bool {
        self.execution_finished
            && (self.alert_timing_started || self.duration <= 0.0)
            && self.hold_until_ms <= now
            && self.pending_work == 0
    }
}

#[derive(Default)]
pub struct Queue {
    queue: VecDeque<Item>,
    active: Option<Item>,
    /// True from start until `execute` returned; blocks the next start (a cancelled
    /// interaction's `execute` cannot be aborted, same as TS).
    processing: bool,
    last_second: Option<i64>,
    pub outbox: Vec<Out>,
}

pub struct Enqueue {
    pub uuid: String,
    pub name: String,
    pub source: Source,
    pub user: Option<Box<UserIdentity>>,
    pub estimated_duration: f64,
    pub execute: Execute,
}

impl Queue {
    pub fn snapshot(&self, now: i64) -> Vec<Interaction> {
        let mut result = Vec::with_capacity(self.queue.len() + 1);
        let mut cumulative = 0;
        if let Some(active) = &self.active {
            let current = active.public(now, 0);
            cumulative += current.eta_seconds;
            result.push(current);
        }
        for item in &self.queue {
            let own = item.duration.ceil().max(0.0) as i64;
            result.push(item.public(now, cumulative + own));
            cumulative += own;
        }
        result
    }

    fn notify_queue(&mut self, now: i64) {
        let snapshot = self.snapshot(now);
        self.outbox.push(Out::Queue(snapshot));
    }

    fn notify_item(&mut self, action: Action, item: Interaction) { self.outbox.push(Out::Interaction(action, item)); }

    fn notify_active(&mut self, action: Action, now: i64) {
        if let Some(active) = &self.active {
            let public = active.public(now, 0);
            self.notify_item(action, public);
        }
    }

    pub fn has(&self, uuid: &str) -> bool {
        self.active.as_ref().is_some_and(|a| a.uuid == uuid) || self.queue.iter().any(|item| item.uuid == uuid)
    }

    fn active_for(&mut self, uuid: &str) -> Option<&mut Item> {
        self.active.as_mut().filter(|active| active.uuid == uuid)
    }

    pub fn enqueue(&mut self, request: Enqueue, now: i64) -> Interaction {
        let item = Item {
            uuid: request.uuid,
            name: if request.name.is_empty() { "Interaction".into() } else { request.name },
            source: request.source,
            state: State::Queued,
            created_at_ms: now,
            started_at_ms: None,
            finished_at_ms: None,
            duration: seconds(request.estimated_duration),
            alert_count: 0,
            error: None,
            user: request.user,
            hold_until_ms: 0,
            execution_finished: false,
            alert_timing_started: false,
            pending_work: 0,
            execute: Some(request.execute),
        };
        let public = item.public(now, 0);
        crate::internal::log::regular(&format!("queue interaction {} ({})", item.name, item.uuid));
        self.queue.push_back(item);
        self.notify_item(Action::Queued, public.clone());
        self.notify_queue(now);
        public
    }

    /// Starts the next interaction if none is running. Returns what the caller must execute.
    pub fn start_next(&mut self, now: i64) -> Option<(Interaction, Execute)> {
        if self.processing || self.active.is_some() { return None; }
        let mut item = self.queue.pop_front()?;
        item.state = State::Active;
        item.started_at_ms = Some(now);
        // An estimate supplied while queued becomes the initial hold once active.
        item.hold_until_ms = now + (item.duration * 1000.0) as i64;
        let execute = item.execute.take()?;
        crate::internal::log::regular(&format!("start interaction {} ({})", item.name, item.uuid));
        let public = item.public(now, 0);
        self.processing = true;
        self.active = Some(item);
        self.notify_item(Action::Start, public.clone());
        self.notify_queue(now);
        Some((public, execute))
    }

    /// `execute` returned (or failed). `uuid` guards against the interaction having been cancelled.
    pub fn execution_done(&mut self, uuid: &str, result: anyhow::Result<()>, now: i64) {
        self.processing = false;
        let Some(active) = self.active_for(uuid) else { return };
        active.execution_finished = true;
        if let Err(error) = result {
            let message = format!("{error:#}");
            crate::internal::log::warn(&format!("interaction {} failed: {message}", active.name));
            active.error = Some(message);
            self.finish_active(State::Failed, now);
        } else {
            self.finish_or_update(uuid, now);
        }
    }

    /// Finishes the active interaction when complete, otherwise publishes an update.
    fn finish_or_update(&mut self, uuid: &str, now: i64) {
        let complete = self.active_for(uuid).is_some_and(|active| active.complete(now));
        if complete {
            self.finish_active(State::Finished, now);
        } else {
            self.notify_active(Action::Update, now);
            self.notify_queue(now);
        }
    }

    fn finish_active(&mut self, state: State, now: i64) {
        let Some(mut finished) = self.active.take() else { return };
        finished.state = state;
        finished.finished_at_ms = Some(now);
        crate::internal::log::regular(&format!("{} interaction {} ({})", match state {
            State::Finished => "finished", State::Cancelled => "cancelled", _ => "failed",
        }, finished.name, finished.uuid));
        let action = match state { State::Cancelled => Action::Cancel, State::Failed => Action::Failed, _ => Action::Finish };
        let public = finished.public(now, 0);
        self.notify_item(action, public);
        self.notify_queue(now);
    }

    /// Called every 250 ms: finishes completed interactions, publishes the queue once per second.
    pub fn tick(&mut self, now: i64) {
        if self.active.as_ref().is_some_and(|active| active.complete(now)) {
            self.finish_active(State::Finished, now);
            return;
        }
        let second = now.div_euclid(1000);
        if self.last_second != Some(second) {
            self.last_second = Some(second);
            self.notify_queue(now);
        }
    }

    pub fn begin_work(&mut self, uuid: &str, label: &str, now: i64) -> bool {
        let Some(active) = self.active_for(uuid) else { return false };
        active.pending_work += 1;
        crate::internal::log::regular(&format!("begin interaction work {}: {label} ({} pending)", active.name, active.pending_work));
        self.notify_active(Action::Update, now);
        self.notify_queue(now);
        true
    }

    pub fn end_work(&mut self, uuid: &str, label: &str, now: i64) -> bool {
        let Some(active) = self.active_for(uuid) else { return false };
        active.pending_work = active.pending_work.saturating_sub(1);
        crate::internal::log::regular(&format!("end interaction work {}: {label} ({} pending)", active.name, active.pending_work));
        self.finish_or_update(uuid, now);
        true
    }

    /// The first alert is visible: the hold now counts down from this instant.
    pub fn mark_alert_started(&mut self, uuid: &str, remaining_seconds: f64, alert_uuid: Option<&str>, now: i64) -> bool {
        let Some(active) = self.active_for(uuid) else { return false };
        if active.alert_timing_started { return false; }
        active.alert_timing_started = true;
        active.hold_until_ms = now + (seconds(remaining_seconds) * 1000.0) as i64;
        crate::internal::log::regular(&format!("start interaction alert timing {}{}", active.name,
            alert_uuid.map(|uuid| format!(" for alert {uuid}")).unwrap_or_default()));
        self.notify_active(Action::Update, now);
        self.notify_queue(now);
        true
    }

    /// An additional alert extends the hold, unless its time was already reserved up front.
    pub fn extend(&mut self, uuid: &str, extra_seconds: f64, alert_uuid: Option<&str>, now: i64) -> bool {
        let extension = seconds(extra_seconds);
        if extension <= 0.0 { return false; }
        let Some(active) = self.active_for(uuid) else { return false };
        let elapsed = active.started_at_ms.map_or(0.0, |started| ((now - started) as f64 / 1000.0).max(0.0));
        let reserved_remaining = (active.duration - elapsed).max(0.0);
        let actual_remaining = ((active.hold_until_ms - now) as f64 / 1000.0).max(0.0);
        let already_reserved = active.alert_count == 0 && reserved_remaining > 0.0 && actual_remaining > 0.0;
        if !already_reserved {
            active.duration += extension;
            active.hold_until_ms = active.hold_until_ms.max(now) + (extension * 1000.0) as i64;
        }
        active.alert_count += 1;
        crate::internal::log::regular(&format!("extend interaction {} by {extension}s{}", active.name,
            alert_uuid.map(|uuid| format!(" for alert {uuid}")).unwrap_or_default()));
        self.notify_active(Action::Update, now);
        self.notify_queue(now);
        true
    }

    pub fn cancel(&mut self, uuid: &str, now: i64) -> bool {
        if uuid.is_empty() { return false; }
        if self.active.as_ref().is_some_and(|active| active.uuid == uuid) {
            self.finish_active(State::Cancelled, now);
            return true;
        }
        let Some(index) = self.queue.iter().position(|item| item.uuid == uuid) else { return false };
        let mut item = self.queue.remove(index).expect("index from position");
        item.state = State::Cancelled;
        item.finished_at_ms = Some(now);
        let public = item.public(now, 0);
        self.notify_item(Action::Cancel, public);
        self.notify_queue(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noop() -> Execute { Box::new(|_| Box::pin(async { Ok(()) })) }

    fn request(uuid: &str, duration: f64) -> Enqueue {
        Enqueue { uuid: uuid.into(), name: uuid.into(), source: Source::Api, user: None, estimated_duration: duration, execute: noop() }
    }

    fn states(queue: &Queue, now: i64) -> Vec<(String, State, i64)> {
        queue.snapshot(now).into_iter().map(|i| (i.uuid, i.state, i.eta_seconds)).collect()
    }

    #[test]
    fn runs_one_at_a_time_in_order() {
        let mut queue = Queue::default();
        queue.enqueue(request("a", 0.0), 0);
        queue.enqueue(request("b", 0.0), 0);
        let (first, _) = queue.start_next(0).unwrap();
        assert_eq!(first.uuid, "a");
        assert!(queue.start_next(0).is_none());
        queue.execution_done("a", Ok(()), 10);
        // No reserved duration: finishes immediately, then the next can start.
        let (second, _) = queue.start_next(10).unwrap();
        assert_eq!(second.uuid, "b");
    }

    #[test]
    fn reserved_duration_holds_until_alert_started_and_elapsed() {
        let mut queue = Queue::default();
        queue.enqueue(request("a", 5.0), 0);
        let (_, _execute) = queue.start_next(0).unwrap();
        queue.execution_done("a", Ok(()), 100);
        // Alert not shown yet: stays active at full ETA, even past the reserved time.
        queue.tick(10_000);
        assert_eq!(states(&queue, 10_000), [("a".into(), State::Active, 5)]);
        // First alert visible with 3s remaining: countdown starts now.
        assert!(queue.mark_alert_started("a", 3.0, None, 10_000));
        assert!(!queue.mark_alert_started("a", 9.0, None, 10_000), "only the first alert rebases");
        assert_eq!(states(&queue, 11_000)[0].2, 2);
        queue.tick(12_999);
        assert_eq!(queue.snapshot(12_999).len(), 1);
        queue.tick(13_000);
        assert!(queue.snapshot(13_000).is_empty());
    }

    #[test]
    fn pending_work_blocks_finish_until_ended() {
        let mut queue = Queue::default();
        queue.enqueue(request("a", 0.0), 0);
        let (_, _execute) = queue.start_next(0).unwrap();
        assert!(queue.begin_work("a", "tts", 1));
        queue.execution_done("a", Ok(()), 2);
        queue.tick(1_000);
        assert_eq!(queue.snapshot(1_000).len(), 1);
        assert!(queue.end_work("a", "tts", 1_100));
        assert!(queue.snapshot(1_100).is_empty());
    }

    #[test]
    fn extend_does_not_double_count_reserved_time() {
        let mut queue = Queue::default();
        queue.enqueue(request("a", 10.0), 0);
        let (_, _execute) = queue.start_next(0).unwrap();
        assert!(queue.extend("a", 10.0, None, 500));
        assert_eq!(queue.snapshot(500)[0].duration, 10.0, "first alert uses the reservation");
        assert!(queue.extend("a", 4.0, None, 600));
        assert_eq!(queue.snapshot(600)[0].duration, 14.0);
        assert!(!queue.extend("a", 0.0, None, 600));
        assert!(!queue.extend("other", 1.0, None, 600));
    }

    #[test]
    fn failure_marks_failed_and_frees_the_slot() {
        let mut queue = Queue::default();
        queue.enqueue(request("a", 5.0), 0);
        queue.enqueue(request("b", 0.0), 0);
        let (_, _execute) = queue.start_next(0).unwrap();
        queue.outbox.clear();
        queue.execution_done("a", Err(anyhow::anyhow!("boom")), 1);
        let Out::Interaction(action, item) = &queue.outbox[0] else { panic!("expected interaction event") };
        assert_eq!((*action, item.state, item.error.as_deref()), (Action::Failed, State::Failed, Some("boom")));
        assert_eq!(queue.start_next(1).unwrap().0.uuid, "b");
    }

    #[test]
    fn cancel_queued_and_active() {
        let mut queue = Queue::default();
        queue.enqueue(request("a", 0.0), 0);
        queue.enqueue(request("b", 0.0), 0);
        queue.enqueue(request("c", 0.0), 0);
        let (_, _execute) = queue.start_next(0).unwrap();
        assert!(queue.cancel("b", 1));
        assert!(!queue.cancel("b", 1));
        assert!(queue.cancel("a", 2));
        // The cancelled interaction's execute is still running: the slot stays blocked...
        assert!(queue.start_next(2).is_none());
        // ...and its late completion must not touch the next interaction.
        queue.execution_done("a", Ok(()), 3);
        assert_eq!(queue.start_next(3).unwrap().0.uuid, "c");
    }

    #[test]
    fn queued_etas_accumulate() {
        let mut queue = Queue::default();
        queue.enqueue(request("a", 4.0), 0);
        queue.enqueue(request("b", 2.5), 0);
        queue.enqueue(request("c", 1.0), 0);
        let (_, _execute) = queue.start_next(0).unwrap();
        let etas: Vec<i64> = queue.snapshot(0).iter().map(|i| i.eta_seconds).collect();
        assert_eq!(etas, [4, 7, 8]);
    }

    #[test]
    fn tick_publishes_queue_once_per_second() {
        let mut queue = Queue::default();
        queue.tick(1_000);
        queue.tick(1_250);
        queue.tick(1_999);
        queue.tick(2_000);
        assert_eq!(queue.outbox.len(), 2);
    }

    #[test]
    fn wire_format_matches_ts() {
        let mut queue = Queue::default();
        queue.enqueue(Enqueue { source: Source::ChannelPoint, ..request("a", 0.0) }, 1_700_000_000_123);
        let value = serde_json::to_value(queue.snapshot(1_700_000_000_123)).unwrap();
        assert_eq!(value[0]["source"], "channel_point");
        assert_eq!(value[0]["state"], "queued");
        assert_eq!(value[0]["created_at"], "2023-11-14T22:13:20.123Z");
        assert!(value[0]["eta"].is_null());
        assert!(value[0].get("started_at").is_none() && value[0].get("error").is_none());
    }
}
