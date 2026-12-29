//! Which other bots are connected, for the events `event_bot2bot_connected` and `event_bot2bot_disconnected`.
//! Each bot watches the others itself, so both sides of a lost connection notice it.
use std::{collections::HashMap, time::{Duration, Instant}};

/// A connection that is back this soon was not lost: the cloud reconnects, and the bots of the local network look for
/// each other every ten seconds only.
const GRACE: Duration = Duration::from_secs(12);

#[derive(Debug, PartialEq)]
pub struct Change { pub id: String, pub name: String, pub connected: bool, pub reason: String }

/// A bot as it is seen now. `reason` says why it is not online.
pub struct Seen { pub id: String, pub name: String, pub online: bool, pub reason: String }

struct Bot { name: String, lost: Option<(Instant, String)> }

/// The bots that are connected as far as the events say.
#[derive(Default)]
pub struct Presence { connected: HashMap<String, Bot> }

impl Presence {
    /// What changed since the last call. A bot that is gone from the list is offline with `gone` as the reason.
    pub fn update(&mut self, now: Instant, seen: &[Seen], gone: &str) -> Vec<Change> {
        let mut changes = Vec::new();
        for bot in seen.iter().filter(|bot| bot.online) {
            if self.connected.insert(bot.id.clone(), Bot { name: bot.name.clone(), lost: None }).is_none() {
                changes.push(Change { id: bot.id.clone(), name: bot.name.clone(), connected: true, reason: String::new() });
            }
        }
        self.connected.retain(|id, bot| {
            let current = seen.iter().find(|seen| seen.id == *id);
            if current.is_some_and(|seen| seen.online) { return true; }
            let (since, reason) = bot.lost.get_or_insert_with(|| (now, current.map_or(gone, |seen| &seen.reason).to_owned()));
            if now.duration_since(*since) < GRACE { return true; }
            changes.push(Change { id: id.clone(), name: bot.name.clone(), connected: false, reason: reason.clone() });
            false
        });
        changes
    }

    /// The same bot has another id now.
    pub fn rename(&mut self, old: &str, new: &str) {
        if let Some(bot) = self.connected.remove(old) { self.connected.entry(new.to_owned()).or_insert(bot); }
    }

    /// A bot that was removed on purpose is not lost.
    pub fn forget(&mut self, id: &str) { self.connected.remove(id); }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(id: &str, online: bool) -> Seen { Seen { id: id.into(), name: format!("Bot {id}"), online, reason: if online { String::new() } else { "offline".into() } } }
    fn told(changes: Vec<Change>) -> Vec<(String, bool, String)> { changes.into_iter().map(|change| (change.id, change.connected, change.reason)).collect() }

    #[test]
    fn a_lost_bot_is_told_once_and_a_short_gap_is_not() {
        let (mut presence, start) = (Presence::default(), Instant::now());
        let at = |seconds| start + Duration::from_secs(seconds);
        assert_eq!(told(presence.update(start, &[seen("a", true), seen("b", false)], "")), [("a".into(), true, String::new())], "b was never there");
        assert!(presence.update(at(1), &[seen("a", false)], "").is_empty());
        assert!(presence.update(at(10), &[seen("a", true)], "").is_empty(), "back in time");
        assert!(presence.update(at(11), &[seen("a", false)], "").is_empty());
        assert!(presence.update(at(22), &[seen("a", false)], "").is_empty(), "counted from the second gap");
        assert_eq!(told(presence.update(at(23), &[seen("a", false)], "")), [("a".into(), false, "offline".into())]);
        assert!(presence.update(at(60), &[seen("a", false)], "").is_empty());
        assert_eq!(told(presence.update(at(61), &[seen("a", true)], "")), [("a".into(), true, String::new())]);
    }

    #[test]
    fn without_the_cloud_its_bots_are_gone() {
        let (mut presence, start) = (Presence::default(), Instant::now());
        presence.update(start, &[seen("a", true)], "");
        assert!(presence.update(start, &[], "cloud").is_empty());
        assert_eq!(told(presence.update(start + GRACE, &[], "cloud")), [("a".into(), false, "cloud".into())]);
    }

    #[test]
    fn a_renamed_or_removed_bot_is_not_lost() {
        let (mut presence, start) = (Presence::default(), Instant::now());
        presence.update(start, &[seen("lan", true), seen("b", true)], "");
        presence.rename("lan", "cloud");
        presence.forget("b");
        for after in [0, 60] { assert!(presence.update(start + Duration::from_secs(after), &[seen("cloud", true)], "").is_empty()); }
    }
}
