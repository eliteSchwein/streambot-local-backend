//! Telling single gifts from gift bombs (TS helper/CommunitySubGiftHelper.ts).
//!
//! A gift bomb produces one `community_sub_gift` summary and one `sub_gift` per recipient. TS
//! correlated them by timing (gifter + plan, 250 ms / 15 s windows) because Twurple's IRC events
//! carry no link. EventSub's `sub_gift` carries `community_gift_id`, the id of the summary, so the
//! link is exact: a recipient belongs to a bomb when its summary announced more than one gift.
//! Recipients that arrive before their summary wait for it, at most `WAIT` (TS: 15 s fallback).
use std::{collections::HashMap, sync::{Mutex, OnceLock}, time::{Duration, Instant}};
use tokio::sync::Notify;

const WAIT: Duration = Duration::from_secs(15);
/// Summaries are kept this long, for recipients that arrive late.
const KEEP: Duration = Duration::from_secs(600);
const MAX_SUMMARIES: usize = 1000;

struct Summaries(HashMap<String, (u64, Instant)>);

impl Summaries {
    fn insert(&mut self, id: &str, total: u64, now: Instant) {
        self.0.retain(|_, (_, at)| now.duration_since(*at) < KEEP);
        if self.0.len() >= MAX_SUMMARIES {
            if let Some(oldest) = self.0.iter().min_by_key(|(_, (_, at))| *at).map(|(id, _)| id.clone()) { self.0.remove(&oldest); }
        }
        self.0.insert(id.to_owned(), (total, now));
    }

    fn total(&self, id: &str) -> Option<u64> { self.0.get(id).map(|(total, _)| *total) }
}

static SUMMARIES: OnceLock<Mutex<Summaries>> = OnceLock::new();
static ARRIVED: Notify = Notify::const_new();

fn summaries() -> std::sync::MutexGuard<'static, Summaries> {
    SUMMARIES.get_or_init(|| Mutex::new(Summaries(HashMap::new()))).lock().unwrap_or_else(|e| e.into_inner())
}

/// TS `registerCommunitySubGift`: a summary announced `total` gifts under `id`.
pub fn register_summary(id: &str, total: u64) {
    if id.is_empty() { return; }
    summaries().insert(id, total, Instant::now());
    ARRIVED.notify_waiters();
}

/// TS `waitForCommunitySubGift`: whether a recipient belongs to a gift bomb and must not run as a single gift.
pub async fn is_part_of_bomb(community_gift_id: Option<&str>) -> bool { is_part_of_bomb_within(community_gift_id, WAIT).await }

async fn is_part_of_bomb_within(community_gift_id: Option<&str>, wait: Duration) -> bool {
    let Some(id) = community_gift_id.filter(|id| !id.is_empty()) else { return false };
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        // Enabled before the lookup, so a summary arriving in between is not missed.
        let arrived = ARRIVED.notified();
        tokio::pin!(arrived);
        arrived.as_mut().enable();
        if let Some(total) = summaries().total(id) { return total > 1; }
        if tokio::time::timeout_at(deadline, arrived).await.is_err() { return false; }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn recipients_without_a_bomb_id_are_single_gifts() {
        assert!(!is_part_of_bomb_within(None, Duration::from_millis(10)).await);
        assert!(!is_part_of_bomb_within(Some(""), Duration::from_millis(10)).await);
    }

    #[tokio::test]
    async fn summary_first_or_recipient_first() {
        register_summary("cg_test_first", 5);
        assert!(is_part_of_bomb_within(Some("cg_test_first"), Duration::from_millis(10)).await);
        // A summary of one gift is a single gift.
        register_summary("cg_test_one", 1);
        assert!(!is_part_of_bomb_within(Some("cg_test_one"), Duration::from_millis(10)).await);
        // The recipient arrives first and waits for the summary.
        let waiting = tokio::spawn(is_part_of_bomb_within(Some("cg_test_late"), Duration::from_secs(5)));
        tokio::time::sleep(Duration::from_millis(30)).await;
        register_summary("cg_test_late", 3);
        assert!(waiting.await.unwrap());
    }

    #[tokio::test]
    async fn a_missing_summary_releases_the_recipient() {
        let started = Instant::now();
        assert!(!is_part_of_bomb_within(Some("cg_test_never"), Duration::from_millis(60)).await);
        assert!(started.elapsed() >= Duration::from_millis(50));
    }

    #[test]
    fn old_summaries_are_pruned_and_the_map_is_bounded() {
        let mut summaries = Summaries(HashMap::new());
        let start = Instant::now();
        summaries.insert("old", 2, start);
        summaries.insert("new", 3, start + KEEP + Duration::from_secs(1));
        assert_eq!((summaries.total("old"), summaries.total("new")), (None, Some(3)));
        for index in 0..MAX_SUMMARIES + 10 { summaries.insert(&format!("id{index}"), 2, start + KEEP + Duration::from_secs(2) + Duration::from_millis(index as u64)); }
        assert!(summaries.0.len() <= MAX_SUMMARIES);
        assert_eq!(summaries.total("id0"), None, "the oldest goes first");
    }
}
