//! Moderator and VIP cache per channel (TS clients/twitch/helper/PermissionHelper.ts).
//!
//! Commands check `has_moderator` / `has_vip`. The cache is filled from Helix and kept current
//! by the moderator/VIP EventSub events. A failed refresh keeps the last known state: a Twitch
//! or network outage must never turn the cache into an empty one.
use super::TwitchClient;
use crate::internal::log;
use anyhow::Result;
use serde::Serialize;
use serde_json::Value;
use std::{collections::HashMap, sync::{Mutex, OnceLock}};

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModeratorInfo {
    pub channel: String,
    pub twitch_user_id: String,
    pub login: String,
    pub display_name: String,
}

#[derive(Default)]
struct State {
    moderators: HashMap<String, Vec<String>>,
    details: HashMap<String, Vec<ModeratorInfo>>,
    vips: HashMap<String, Vec<String>>,
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();
type Notifier = Box<dyn Fn() + Send + Sync>;
static NOTIFIER: Mutex<Option<Notifier>> = Mutex::new(None);

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// TS `setModeratorUpdateNotifier`: called whenever the moderator or VIP lists change
/// (the cloud sync and the user list roles hang off it).
#[allow(dead_code)] // PORT-LINK(cloud): CloudClient.syncModerators (the user list roles follow on their own)
pub fn set_update_notifier(callback: Option<Notifier>) {
    *NOTIFIER.lock().unwrap_or_else(|e| e.into_inner()) = callback;
}

fn notify_update() {
    super::user_list::refresh_roles();
    if let Some(callback) = NOTIFIER.lock().unwrap_or_else(|e| e.into_inner()).as_ref() { callback(); }
}

/// TS `String(a ?? b ?? ...).trim()`: the first key that is not null/undefined, `None` if there is none.
fn first_present(source: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().filter_map(|key| source.get(*key)).find(|value| !value.is_null())
        .map(|value| match value { Value::String(text) => text.trim().to_owned(), other => other.to_string() })
}

fn first_text(source: &Value, keys: &[&str]) -> String { first_present(source, keys).unwrap_or_default() }

/// Twurple's `HelixUser`-like shape of a Helix `user_id/user_login/user_name` entry, which is what
/// the TS code receives from `bot.getMods()` / `getVips()`.
fn twurple_user(helix: &Value) -> Value {
    serde_json::json!({"userId": helix["user_id"], "userName": helix["user_login"], "userDisplayName": helix["user_name"]})
}

/// A moderator from a Twurple style object (`userId`, `userName`, `userDisplayName`).
fn normalize_moderator(channel: &str, source: &Value) -> ModeratorInfo {
    let login = first_text(source, &["userName", "userLogin", "name", "user_name"]);
    let display_name = first_present(source, &["userDisplayName", "displayName", "user_name"]).unwrap_or_else(|| login.clone());
    ModeratorInfo { channel: channel.to_owned(), twitch_user_id: first_text(source, &["userId", "id", "user_id"]), login, display_name }
}

fn user_id(source: &Value) -> String { first_text(source, &["userId", "id", "user_id"]) }

impl State {
    fn add_moderator(&mut self, channel: &str, source: &Value) -> bool {
        let moderator = normalize_moderator(channel, source);
        if moderator.twitch_user_id.is_empty() { return false; }
        let ids = self.moderators.entry(channel.to_owned()).or_default();
        let mut changed = false;
        if !ids.contains(&moderator.twitch_user_id) { ids.push(moderator.twitch_user_id.clone()); changed = true; }
        let details = self.details.entry(channel.to_owned()).or_default();
        match details.iter_mut().find(|entry| entry.twitch_user_id == moderator.twitch_user_id) {
            Some(existing) => *existing = moderator,
            None => { details.push(moderator); changed = true; }
        }
        changed
    }

    fn remove_moderator(&mut self, channel: &str, source: &Value) -> bool {
        let id = user_id(source);
        if id.is_empty() { return false; }
        let ids = self.moderators.entry(channel.to_owned()).or_default();
        let details = self.details.entry(channel.to_owned()).or_default();
        let (ids_before, details_before) = (ids.len(), details.len());
        ids.retain(|existing| *existing != id);
        details.retain(|entry| entry.twitch_user_id != id);
        ids.len() != ids_before || details.len() != details_before
    }

    fn add_vip(&mut self, channel: &str, source: &Value) -> bool {
        let id = user_id(source);
        let vips = self.vips.entry(channel.to_owned()).or_default();
        if id.is_empty() || vips.contains(&id) { return false; }
        vips.push(id);
        true
    }

    fn remove_vip(&mut self, channel: &str, source: &Value) -> bool {
        let id = user_id(source);
        if id.is_empty() { return false; }
        let vips = self.vips.entry(channel.to_owned()).or_default();
        let before = vips.len();
        vips.retain(|existing| *existing != id);
        vips.len() != before
    }

    /// Replaces a channel's lists with freshly fetched ones (deduplicated, entries without an id dropped).
    fn replace(&mut self, channel: &str, moderators: &[Value], vips: &[Value]) -> (usize, usize) {
        let (mut ids, mut details, mut vip_ids) = (Vec::new(), Vec::new(), Vec::new());
        for source in moderators {
            let moderator = normalize_moderator(channel, source);
            if moderator.twitch_user_id.is_empty() || ids.contains(&moderator.twitch_user_id) { continue; }
            ids.push(moderator.twitch_user_id.clone());
            details.push(moderator);
        }
        for source in vips {
            let id = user_id(source);
            if !id.is_empty() && !vip_ids.contains(&id) { vip_ids.push(id); }
        }
        let counts = (ids.len(), vip_ids.len());
        self.moderators.insert(channel.to_owned(), ids);
        self.details.insert(channel.to_owned(), details);
        self.vips.insert(channel.to_owned(), vip_ids);
        counts
    }
}

pub fn add_moderator_permission(channel: &str, event: &Value) {
    if state().add_moderator(channel, event) { notify_update(); }
}
pub fn remove_moderator_permission(channel: &str, event: &Value) {
    if state().remove_moderator(channel, event) { notify_update(); }
}
pub fn add_vip_permission(channel: &str, event: &Value) {
    if state().add_vip(channel, event) { notify_update(); }
}
pub fn remove_vip_permission(channel: &str, event: &Value) {
    if state().remove_vip(channel, event) { notify_update(); }
}

pub fn has_vip(channel: &str, user_id: &str) -> bool {
    state().vips.get(channel).is_some_and(|ids| ids.iter().any(|id| id == user_id))
}
pub fn has_moderator(channel: &str, user_id: &str) -> bool {
    state().moderators.get(channel).is_some_and(|ids| ids.iter().any(|id| id == user_id))
}

/// TS `getModeratorsForCloud`: every known moderator once; an entry with a login wins over one without.
#[allow(dead_code)] // PORT-LINK(cloud): CloudClient.syncModerators
pub fn moderators_for_cloud() -> Vec<ModeratorInfo> {
    let mut unique: Vec<ModeratorInfo> = Vec::new();
    let mut channels: Vec<_> = state().details.iter().map(|(channel, entries)| (channel.clone(), entries.clone())).collect();
    channels.sort_by(|a, b| a.0.cmp(&b.0));
    for moderator in channels.into_iter().flat_map(|(_, entries)| entries) {
        if moderator.twitch_user_id.is_empty() { continue; }
        match unique.iter_mut().find(|known| known.twitch_user_id == moderator.twitch_user_id) {
            Some(known) => if known.login.is_empty() && !moderator.login.is_empty() { *known = moderator },
            None => unique.push(moderator),
        }
    }
    unique
}

/// Fetches both lists first and only replaces the cache once both requests succeeded.
async fn load_channel(client: &TwitchClient, channel: &str) -> Result<()> {
    let user = client.user_by_login(channel).await?.ok_or_else(|| anyhow::anyhow!("channel {channel} not found"))?;
    let id = user["id"].as_str().unwrap_or_default();
    let moderators = client.moderators(id).await?;
    let vips = client.vips(id).await?;
    let (moderators, vips): (Vec<_>, Vec<_>) = (moderators.iter().map(twurple_user).collect(), vips.iter().map(twurple_user).collect());
    let (moderator_count, vip_count) = state().replace(channel, &moderators, &vips);
    log::regular(&format!("twitch permissions loaded for {channel}: {moderator_count} moderator(s), {vip_count} vip(s)"));
    Ok(())
}

/// TS `registerPermissions`: refresh every configured channel, keeping the old state on failure.
pub async fn register(client: &TwitchClient) {
    let mut changed = false;
    for channel in &client.channels {
        match load_channel(client, channel).await {
            Ok(()) => changed = true,
            Err(error) => log::warn(&format!("twitch permission refresh failed for {channel}; keeping last known permissions: {error:#}")),
        }
    }
    if changed { notify_update(); }
}

/// TS `resetChannelPermissions`.
pub async fn reset_channel(client: &TwitchClient, channel: &str) {
    match load_channel(client, channel).await {
        Ok(()) => notify_update(),
        Err(error) => log::warn(&format!("twitch permission reset failed for {channel}; keeping last known permissions: {error:#}")),
    }
}

/// TS `addModeratorsToChannelFromExternal`: shared chat guests' moderators may moderate here too.
#[allow(dead_code)] // called by the shared chat session event, which is not ported yet
pub async fn add_moderators_from_external(client: &TwitchClient, channel: &str, from_channel: &str) {
    let fetched = async {
        let user = client.user_by_login(from_channel).await?.ok_or_else(|| anyhow::anyhow!("channel {from_channel} not found"))?;
        client.moderators(user["id"].as_str().unwrap_or_default()).await
    }.await;
    match fetched {
        Ok(moderators) => {
            let mut state = state();
            let changed = moderators.iter().map(twurple_user).fold(false, |changed, moderator| {
                let id = user_id(&moderator);
                let known = state.moderators.get(channel).is_some_and(|ids| ids.contains(&id));
                // Only genuinely new moderators count as a change (TS skips known ids).
                if id.is_empty() || known { changed } else { state.add_moderator(channel, &moderator) || changed }
            });
            drop(state);
            if changed { notify_update(); }
        }
        Err(error) => log::warn(&format!("shared-chat moderator sync failed for {from_channel}; keeping existing permissions: {error:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn moderator_add_remove_and_flags() {
        let mut state = State::default();
        let event = json!({"userId": "5", "userName": "mod", "userDisplayName": "Mod"});
        assert!(state.add_moderator("chan", &event));
        assert!(!state.add_moderator("chan", &event), "adding twice is no change");
        assert_eq!(state.details["chan"], [ModeratorInfo { channel: "chan".into(), twitch_user_id: "5".into(), login: "mod".into(), display_name: "Mod".into() }]);
        assert!(!state.add_moderator("chan", &json!({})), "no id, no moderator");
        assert!(state.remove_moderator("chan", &json!({"user_id": " 5 "})));
        assert!(!state.remove_moderator("chan", &json!({"userId": "5"})));
        assert!(state.moderators["chan"].is_empty() && state.details["chan"].is_empty());
    }

    #[test]
    fn fetched_moderators_keep_login_and_display_name_apart() {
        let helix = json!({"user_id": "9", "user_login": "x", "user_name": "XDisplay"});
        let moderator = normalize_moderator("c", &twurple_user(&helix));
        assert_eq!((moderator.twitch_user_id.as_str(), moderator.login.as_str(), moderator.display_name.as_str()), ("9", "x", "XDisplay"));
        let bare = normalize_moderator("c", &json!({"id": 3, "userName": "only"}));
        assert_eq!((bare.twitch_user_id.as_str(), bare.display_name.as_str()), ("3", "only"), "display name falls back to the login");
    }

    #[test]
    fn vips_add_remove() {
        let mut state = State::default();
        assert!(state.add_vip("c", &json!({"userId": "1"})));
        assert!(!state.add_vip("c", &json!({"userId": "1"})));
        assert!(state.remove_vip("c", &json!({"userId": "1"})));
        assert!(!state.remove_vip("c", &json!({"userId": "1"})));
    }

    #[test]
    fn refresh_replaces_deduplicated_and_skips_idless_entries() {
        let mut state = State::default();
        state.add_moderator("c", &json!({"userId": "old"}));
        let counts = state.replace("c",
            &[json!({"userId": "1", "userName": "a"}), json!({"userId": "1"}), json!({"userName": "noid"})],
            &[json!({"userId": "7"}), json!({"userId": "7"})]);
        assert_eq!(counts, (1, 1));
        assert_eq!(state.moderators["c"], ["1"]);
        assert_eq!(state.vips["c"], ["7"]);
    }

    #[test]
    fn global_lookups_and_notifier() {
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        set_update_notifier(Some(Box::new(move || { counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst); })));
        add_moderator_permission("perm_test_chan", &json!({"userId": "42", "userName": "m"}));
        add_moderator_permission("perm_test_chan", &json!({"userId": "42", "userName": "m"}));
        add_vip_permission("perm_test_chan", &json!({"userId": "43"}));
        assert!(has_moderator("perm_test_chan", "42") && !has_moderator("perm_test_chan", "43"));
        assert!(has_vip("perm_test_chan", "43") && !has_vip("other", "43"));
        assert!(hits.load(std::sync::atomic::Ordering::SeqCst) >= 2, "changes notify, repeats do not");
        assert!(moderators_for_cloud().iter().any(|m| m.twitch_user_id == "42"));
        set_update_notifier(None);
    }
}
