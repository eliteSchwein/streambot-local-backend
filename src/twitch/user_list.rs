//! The chatters of the primary channel sorted by role (TS helper/TwitchUserListHelper.ts):
//! `notify_twitch_user_list` for the panels, and the list the currency payouts read.
//! Twitch has no join/leave events, so the list is reconciled every 30 seconds.
use super::{permissions, TwitchClient};
use crate::{internal::log, server::registry};
use serde_json::{json, Value};
use std::{sync::{Mutex, MutexGuard}, time::{SystemTime, UNIX_EPOCH}};

#[derive(Clone, PartialEq)]
struct Entry { id: String, login: String, display_name: String }

impl Entry {
    fn to_value(&self) -> Value { json!({"id": self.id, "login": self.login, "display_name": self.display_name}) }
}

/// What a panel gets. `updated_at` is left out when telling whether anything changed.
#[derive(Clone, Default, PartialEq)]
struct Lists { channel: String, total: usize, streamer: Vec<Entry>, moderator: Vec<Entry>, vips: Vec<Entry>, normal: Vec<Entry> }

#[derive(Default)]
struct State { chatters: Vec<Entry>, lists: Lists, updated_at: u64 }

static STATE: Mutex<State> = Mutex::new(State { chatters: Vec::new(), lists: Lists { channel: String::new(), total: 0, streamer: Vec::new(), moderator: Vec::new(), vips: Vec::new(), normal: Vec::new() }, updated_at: 0 });
static REFRESH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn state() -> MutexGuard<'static, State> { STATE.lock().unwrap_or_else(|error| error.into_inner()) }

fn now_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|elapsed| elapsed.as_millis() as u64).unwrap_or(0) }

/// A Helix chatter (`user_id`, `user_login`, `user_name`).
fn entry(chatter: &Value) -> Entry {
    let text = |key: &str| chatter[key].as_str().unwrap_or_default().to_owned();
    Entry { id: text("user_id"), login: text("user_login"), display_name: if chatter["user_name"].is_null() { text("user_login") } else { text("user_name") } }
}

/// `localeCompare(..., {sensitivity: "base"})`, approximated by comparing lower case.
fn by_name(a: &Entry, b: &Entry) -> std::cmp::Ordering { a.display_name.to_lowercase().cmp(&b.display_name.to_lowercase()) }

/// Sorts the chatters into streamer, moderators, VIPs and everybody else.
fn build(chatters: &[Entry], channel: &str, broadcaster_id: &str, is_moderator: impl Fn(&str) -> bool, is_vip: impl Fn(&str) -> bool) -> Lists {
    let mut lists = Lists { channel: channel.to_lowercase(), total: chatters.len(), ..Default::default() };
    for user in chatters.iter().filter(|user| !user.id.is_empty()) {
        let group = if user.id == broadcaster_id { &mut lists.streamer } else if is_moderator(&user.id) { &mut lists.moderator } else if is_vip(&user.id) { &mut lists.vips } else { &mut lists.normal };
        group.push(user.clone());
    }
    for group in [&mut lists.streamer, &mut lists.moderator, &mut lists.vips, &mut lists.normal] { group.sort_by(by_name); }
    lists
}

fn payload_of(state: &State) -> Value {
    let list = |entries: &[Entry]| Value::Array(entries.iter().map(Entry::to_value).collect());
    let lists = &state.lists;
    json!({"channel": lists.channel, "updated_at": state.updated_at, "total": lists.total,
        "streamer": list(&lists.streamer), "moderator": list(&lists.moderator), "vips": list(&lists.vips), "normal": list(&lists.normal)})
}

/// TS `getTwitchUserListPayload`
pub fn payload() -> Value { payload_of(&state()) }

/// Rebuilds the roles from the cached chatters and tells the panels when the lists changed.
fn publish_if_changed(client: &TwitchClient) {
    let channel = client.primary_channel_name().unwrap_or_default().to_owned();
    let broadcaster = client.primary_channel_id().unwrap_or_default().to_owned();
    let changed = {
        let mut state = state();
        if !super::is_current(client) { return; }
        let next = build(&state.chatters, &channel, &broadcaster, |id| permissions::has_moderator(&channel.to_lowercase(), id), |id| permissions::has_vip(&channel.to_lowercase(), id));
        state.updated_at = now_ms();
        let changed = next != state.lists;
        if changed { state.lists = next; }
        changed
    };
    if changed { registry::notify("notify_twitch_user_list", payload()); }
}

/// TS `refreshTwitchUserList`. A failure keeps the cached list.
pub async fn refresh() {
    let Some(client) = super::client() else { return };
    if client.primary_channel_id().is_none() { return; }
    let Ok(_refresh) = REFRESH.try_lock() else { return };
    let result = chatters(&client).await;
    match result {
        Ok(chatters) => {
            let count = chatters.len();
            {
                let mut state = state();
                if !super::is_current(&client) { return; }
                state.chatters = chatters;
            }
            publish_if_changed(&client);
            log::debug(&format!("twitch user list refreshed: {count} chatter(s)"));
        }
        Err(error) => { log::warn("twitch user list refresh failed; keeping cached user list"); log::warn(&format!("{error:#}")); }
    }
}

async fn chatters(client: &TwitchClient) -> anyhow::Result<Vec<Entry>> {
    let id = client.primary_channel_id().unwrap_or_default();
    let mut unique: Vec<Entry> = Vec::new();
    for chatter in client.get_all("chat/chatters", &[("broadcaster_id", id), ("moderator_id", id)]).await? {
        let user = entry(&chatter);
        if user.id.is_empty() { continue; }
        // The last entry of an id wins, in order of first appearance.
        match unique.iter_mut().find(|known| known.id == user.id) { Some(known) => *known = user, None => unique.push(user) }
    }
    Ok(unique)
}

/// TS `refreshTwitchUserListRoles`: a moderator or VIP changed; no new Helix call needed.
pub fn refresh_roles() {
    if state().chatters.is_empty() { return; }
    if let Some(client) = super::client() { publish_if_changed(&client); }
}

/// Subscribers get the (still empty) list right away (TS `initialSend`).
pub fn init() { registry::notify("notify_twitch_user_list", payload()); }

pub(super) fn clear() {
    *state() = State::default();
    init();
}

/// Reconciles every 30 seconds until dropped (TS `SchedulerHelper`).
pub async fn keep_fresh() {
    refresh().await;
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
    interval.tick().await;
    loop { interval.tick().await; refresh().await; }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chatter(id: &str, name: &str) -> Entry { Entry { id: id.into(), login: name.to_lowercase(), display_name: name.into() } }

    #[test]
    fn chatters_are_sorted_into_roles_and_names() {
        let chatters = [chatter("1", "Zed"), chatter("2", "bob"), chatter("3", "Anna"), chatter("4", "Cy"), chatter("5", "dan"), chatter("", "ghost"), chatter("9", "Streamer")];
        let lists = build(&chatters, "StreamerLogin", "9", |id| id == "3" || id == "4", |id| id == "4" || id == "2");
        let names = |entries: &[Entry]| entries.iter().map(|entry| entry.display_name.clone()).collect::<Vec<_>>();
        assert_eq!((names(&lists.streamer), names(&lists.moderator), names(&lists.vips), names(&lists.normal)), (vec!["Streamer".to_owned()], vec!["Anna".to_owned(), "Cy".to_owned()], vec!["bob".to_owned()], vec!["dan".to_owned(), "Zed".to_owned()]));
        assert_eq!((lists.total, lists.channel.as_str()), (7, "streamerlogin"), "total counts every cached chatter, the channel is lower case");
    }

    #[test]
    fn helix_chatters_become_entries() {
        let user = entry(&json!({"user_id": "7", "user_login": "bob", "user_name": "Bob"}));
        assert_eq!((user.id.as_str(), user.login.as_str(), user.display_name.as_str()), ("7", "bob", "Bob"));
        assert_eq!(entry(&json!({"user_id": "7", "user_login": "bob"})).display_name, "bob");
    }

    #[test]
    fn the_payload_has_the_ts_shape() {
        let state = State { lists: Lists { channel: "c".into(), total: 1, normal: vec![chatter("1", "A")], ..Default::default() }, updated_at: 5, ..Default::default() };
        assert_eq!(payload_of(&state), json!({"channel": "c", "updated_at": 5, "total": 1, "streamer": [], "moderator": [], "vips": [], "normal": [{"id": "1", "login": "a", "display_name": "A"}]}));
    }
}
