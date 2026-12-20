//! Which event (interaction/alert/TTS) a chat message started (TS helper/MessageEventLinkHelper.ts),
//! so deleting the message can cancel it again.
use std::{collections::HashMap, sync::{Mutex, OnceLock}, time::{Duration, Instant}};

/// Message ids are only needed for a short period; keeping them forever would leak.
const TTL: Duration = Duration::from_secs(60 * 60);
const MAX_ENTRIES: usize = 5000;
const CLEANUP_EVERY: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Links {
    entries: HashMap<String, (String, Instant)>,
    /// Insertion order, for trimming the oldest entries (the TS `Map` iterates in insertion order).
    order: Vec<String>,
    last_cleanup: Option<Instant>,
}

static LINKS: OnceLock<Mutex<Links>> = OnceLock::new();

fn links() -> std::sync::MutexGuard<'static, Links> {
    LINKS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

impl Links {
    fn cleanup(&mut self, now: Instant, force: bool) {
        let due = self.last_cleanup.is_none_or(|last| now.duration_since(last) >= CLEANUP_EVERY);
        if !force && !due && self.entries.len() <= MAX_ENTRIES { return; }
        self.last_cleanup = Some(now);
        self.entries.retain(|_, (_, created)| now.duration_since(*created) <= TTL);
        self.order.retain(|id| self.entries.contains_key(id));
        // Hard bound for very busy streams: drop the oldest first.
        while self.entries.len() > MAX_ENTRIES && !self.order.is_empty() {
            let oldest = self.order.remove(0);
            self.entries.remove(&oldest);
        }
    }

    fn link(&mut self, message_id: &str, event_uuid: &str, now: Instant) {
        if message_id.is_empty() || event_uuid.is_empty() { return; }
        self.cleanup(now, false);
        if self.entries.insert(message_id.to_owned(), (event_uuid.to_owned(), now)).is_none() {
            self.order.push(message_id.to_owned());
        }
    }

    fn get(&mut self, message_id: &str, now: Instant) -> Option<String> {
        let (uuid, created) = self.entries.get(message_id)?;
        if now.duration_since(*created) > TTL {
            self.unlink_message(message_id);
            return None;
        }
        Some(uuid.clone())
    }

    fn unlink_message(&mut self, message_id: &str) {
        self.entries.remove(message_id);
        self.order.retain(|id| id != message_id);
    }

    fn unlink_event(&mut self, event_uuid: &str) {
        self.entries.retain(|_, (uuid, _)| uuid != event_uuid);
        self.order.retain(|id| self.entries.contains_key(id));
    }
}

pub fn link_message_to_event(message_id: Option<&str>, event_uuid: Option<&str>) {
    links().link(message_id.unwrap_or_default(), event_uuid.unwrap_or_default(), Instant::now());
}
pub fn event_uuid_by_message_id(message_id: &str) -> Option<String> { links().get(message_id, Instant::now()) }
pub fn unlink_message(message_id: &str) { links().unlink_message(message_id); }
#[allow(dead_code)] // called by the interaction/alert cleanup once alerts are ported
pub fn unlink_event(event_uuid: &str) { links().unlink_event(event_uuid); }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_are_found_and_removed() {
        let mut links = Links::default();
        let now = Instant::now();
        links.link("m1", "e1", now);
        links.link("m2", "e1", now);
        links.link("", "e1", now);
        links.link("m3", "", now);
        assert_eq!(links.entries.len(), 2);
        assert_eq!(links.get("m1", now).as_deref(), Some("e1"));
        links.unlink_message("m1");
        assert_eq!(links.get("m1", now), None);
        links.unlink_event("e1");
        assert!(links.entries.is_empty() && links.order.is_empty());
    }

    #[test]
    fn old_links_expire() {
        let mut links = Links::default();
        let start = Instant::now();
        links.link("m", "e", start);
        assert_eq!(links.get("m", start + TTL), Some("e".into()));
        assert_eq!(links.get("m", start + TTL + Duration::from_secs(1)), None);
        assert!(links.entries.is_empty());
    }

    #[test]
    fn the_oldest_entries_are_trimmed_when_too_many() {
        let mut links = Links::default();
        let now = Instant::now();
        for index in 0..MAX_ENTRIES + 10 { links.link(&format!("m{index}"), "e", now); }
        links.cleanup(now, true);
        assert_eq!(links.entries.len(), MAX_ENTRIES);
        assert!(!links.entries.contains_key("m0") && links.entries.contains_key("m5009"));
    }
}
