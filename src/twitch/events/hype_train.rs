//! Hype train (TS event_sub/ChannelHypeTrainBeginEvent.ts, ...ProgressEvent.ts, ...EndEvent.ts and the
//! level tracking of Client.ts). EventSub delivery order is not guaranteed, so the tracker follows
//! the train by id and tolerates a progress event arriving first.
use super::*;
use crate::twitch::shield;

/// The train being followed and its last known level (TS `hypeTrainId` / `hypeTrainLevel`).
#[derive(Debug, Default, PartialEq)]
struct Tracker { id: Option<String>, level: Option<u64> }

impl Tracker {
    /// TS `getHypeTrainLevel(id)`: another train's level is unknown.
    fn level_of(&self, id: Option<&str>) -> Option<u64> {
        match (id, &self.id) { (Some(id), Some(tracked)) if id != tracked => None, _ => self.level }
    }

    /// TS `setHypeTrainLevel`: an id is adopted, a missing one keeps the old.
    fn set(&mut self, level: Option<u64>, id: Option<&str>) {
        if let Some(id) = id { self.id = Some(id.to_owned()); }
        self.level = level;
    }

    /// TS `resetHypeTrainLevel`.
    fn reset(&mut self, level: Option<u64>, id: Option<&str>) {
        self.id = id.map(str::to_owned);
        self.level = level;
    }
}

static TRACKER: Mutex<Tracker> = Mutex::new(Tracker { id: None, level: None });

fn tracker() -> std::sync::MutexGuard<'static, Tracker> { TRACKER.lock().unwrap_or_else(|e| e.into_inner()) }

/// `String(event.id ?? '').trim() || undefined`.
fn train_id(payload: &Value) -> Option<String> { Some(payload["id"].as_str()?.trim().to_owned()).filter(|id| !id.is_empty()) }

fn level_of(payload: &Value) -> Option<u64> { payload["level"].as_u64() }

fn shield_blocks() -> bool {
    if shield::is_active() { log::warn("Shield mode active!"); }
    shield::is_active()
}

/// TS `ChannelHypeTrainBeginEvent.handle`.
pub(super) fn begin(event: &'static Event, payload: Value, event_uuid: String) -> BoxFuture<'static, anyhow::Result<()>> {
    Box::pin(async move {
        let (id, level) = (train_id(&payload), level_of(&payload));
        let (tracked_id, tracked_level) = {
            let mut tracker = tracker();
            let tracked = (tracker.id.clone(), tracker.level_of(id.as_deref()));
            if id.is_none() || tracked.0.is_none() || tracked.0 != id {
                tracker.reset(level, id.as_deref());
            } else if level.is_some_and(|level| tracked.1.is_none_or(|known| level > known)) {
                tracker.set(level, id.as_deref());
            }
            tracked
        };
        let keeping = tracked_level.filter(|known| tracked_id == id && level.is_some_and(|level| known > &level));
        log::regular(&format!("hype train begin{}{}", level.map(|level| format!(" at level {level}")).unwrap_or_default(), keeping.map(|known| format!(" (keeping level {known})")).unwrap_or_default()));
        if shield_blocks() { return Ok(()); }
        let object = event_object(event, &payload);
        trigger_configured_event(event.config_name, macro_variables(object, &event_uuid), Some(interaction_name(event.config_name))).await;
        Ok(())
    })
}

pub(super) const LEVEL_UP_CONFIG: &str = "event_twitch_hype_train_level_up";

/// TS `ChannelHypeTrainProgressEvent.handle`: a higher level also runs the level up event.
pub(super) fn progress(event: &'static Event, payload: Value, event_uuid: String) -> BoxFuture<'static, anyhow::Result<()>> {
    Box::pin(async move {
        let (id, level) = (train_id(&payload), level_of(&payload));
        let mut previous = tracker().level_of(id.as_deref());
        // The first notification we get for a train may already be level 2+: that is a step from the level before.
        if let (Some(level), None) = (level, previous) {
            previous = Some(if level > 1 { level - 1 } else { level });
            let tracked = tracker().id.clone();
            if let (Some(id), Some(tracked)) = (&id, tracked) { if &tracked != id { log::regular(&format!("hype train progress switched train: {tracked} -> {id}")); } }
        }
        log::regular(&format!("hype train progress{}", level.map(|level| format!(" level={level}{}", previous.map(|previous| format!(" previous={previous}")).unwrap_or_default())).unwrap_or_default()));

        let object = event_object(event, &payload);
        if let Some(level) = level {
            tracker().set(Some(level), id.as_deref());
            if let Some(previous) = previous.filter(|previous| level > *previous) {
                log::regular(&format!("hype train level up: {previous} -> {level}"));
                if !shield::is_active() {
                    let mut level_up = object.clone();
                    level_up["previousLevel"] = json!(previous);
                    trigger_configured_event(LEVEL_UP_CONFIG, macro_variables(level_up, &event_uuid), Some(interaction_name(LEVEL_UP_CONFIG))).await;
                }
            }
        }
        if shield_blocks() { return Ok(()); }
        trigger_configured_event(event.config_name, macro_variables(object, &event_uuid), Some(interaction_name(event.config_name))).await;
        Ok(())
    })
}

/// TS `ChannelHypeTrainEndEvent.handle`: an end of a train other than the followed one is stale.
pub(super) fn end(event: &'static Event, payload: Value, event_uuid: String) -> BoxFuture<'static, anyhow::Result<()>> {
    Box::pin(async move {
        let id = train_id(&payload);
        {
            let mut tracker = tracker();
            if id.is_none() || tracker.id.is_none() || tracker.id == id { tracker.reset(None, None); }
            else { log::regular(&format!("ignore stale hype train end for {}; active train is {}", id.as_deref().unwrap_or_default(), tracker.id.as_deref().unwrap_or_default())); }
        }
        log::regular("hype train end");
        if shield_blocks() { return Ok(()); }
        log::regular(&format!("dispatch hype train end -> {}", event.config_name));
        let object = event_object(event, &payload);
        trigger_configured_event(event.config_name, macro_variables(object, &event_uuid), Some(interaction_name(event.config_name))).await;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_belong_to_their_train() {
        let mut tracker = Tracker::default();
        assert_eq!(tracker.level_of(Some("a")), None);
        tracker.set(Some(3), Some("a"));
        assert_eq!((tracker.level_of(Some("a")), tracker.level_of(None), tracker.level_of(Some("b"))), (Some(3), Some(3), None), "another train has no known level");
        tracker.set(Some(4), None);
        assert_eq!(tracker, Tracker { id: Some("a".into()), level: Some(4) }, "a missing id keeps the followed train");
        tracker.reset(Some(1), Some("b"));
        assert_eq!(tracker, Tracker { id: Some("b".into()), level: Some(1) });
        tracker.reset(None, None);
        assert_eq!(tracker, Tracker::default());
    }

    #[test]
    fn ids_and_levels_read_like_ts() {
        assert_eq!(train_id(&json!({"id": "  t1 "})), Some("t1".into()));
        assert_eq!((train_id(&json!({"id": ""})), train_id(&json!({}))), (None, None));
        assert_eq!((level_of(&json!({"level": 4})), level_of(&json!({"level": "x"})), level_of(&json!({}))), (Some(4), None, None));
    }
}
