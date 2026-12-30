//! Twitch events (TS clients/twitch/events/event_sub/* + BaseEvent + the
//! `triggerConfiguredEvent` part of helper/EventHelper.ts).
//!
//! An event notification becomes a macro named after its config (e.g.
//! `event_twitch_follow`), run as an interaction. Macro variables use the
//! property names Twurple exposed (`userDisplayName`, `broadcasterName`, ...) so
//! existing macros keep working; Twitch's snake_case payloads are mapped per event.
//!
//! All 39 TS events are ported: the table below holds the generic ones, `chat`, `notice` (sub, resub, gifts,
//! raid), `channel`, `polls`, `hype_train` and `points` the ones with their own handler.
//! Events that queue alerts keep their slot until the alerts are done (TS `queryEvent` / `waitUntil(!isEventQueried)`), see `wait_for_alerts`.
use super::{client::TwitchClient, data, permissions, shield, sub_months, users, eventsub::{self, Notification, Subscription}};
use futures_util::future::BoxFuture;

mod channel;
mod chat;
mod hype_train;
mod notice;
mod points;
mod polls;
use crate::{interactions::{self, queue::Source}, internal::{log, runtime}, macros, overlay};
use serde_json::{json, Map, Value};
use std::{collections::HashMap, sync::{Mutex, OnceLock}, time::Duration};
use tokio::sync::mpsc;

type Fields = &'static [(&'static str, &'static str)];

type ExtraFields = fn(&Value, &mut Map<String, Value>);
type Handler = fn(&'static Event, Value, String) -> BoxFuture<'static, anyhow::Result<()>>;

struct Event {
    /// TS `name`: used for limits and the event uuid.
    name: &'static str,
    /// TS `configName`: the macro that handles it.
    config_name: &'static str,
    kind: &'static str,
    /// For `channel.chat.notification`: the `notice_type` this event is for (one subscription, many events).
    notice_type: Option<&'static str>,
    version: &'static str,
    /// Maximum events of this kind being handled at once per channel (TS `eventLimit`).
    limit: usize,
    /// Seconds a handled event keeps its slot (TS `eventCooldown`).
    cooldown: u64,
    /// What the subscription condition needs besides the broadcaster.
    condition: Condition,
    /// Twitch payload field -> Twurple property, copied as is.
    fields: &'static [Fields],
    /// Twitch payload field -> Twurple property, for timestamps (Twurple hands out `Date`s,
    /// which the macro sanitizer turns into `toISOString()` strings).
    dates: Fields,
    /// Adds what the plain field mapping cannot express (nested objects).
    extra: Option<ExtraFields>,
    /// TS `logRegular` line of the handler.
    log: fn(&Value) -> String,
    /// Runs after the log line, before the shield check: `(primary channel name, event object)`.
    effect: Option<fn(&str, &Value)>,
    /// Refreshes the cached stream and category first (TS `updateTwitchStreamData/CategoryData`);
    /// a failure aborts the event like the TS exception does.
    refresh_stream: bool,
    /// TS registers these only for affiliate/partner channels (Client.registerEvents).
    monetization: bool,

    /// TS `shouldHandleEvent`: checked before a slot and uuid are used up.
    should_handle: Option<fn(Value) -> BoxFuture<'static, bool>>,
    /// Replaces the generic `handle` (TS `handle()` overrides): `(event, payload, event uuid)`.
    handler: Option<Handler>,
}

/// The `condition` of an EventSub subscription.
#[derive(Clone, Copy, PartialEq)]
enum Condition {
    /// `{broadcaster_user_id}`
    Broadcaster,
    /// `{broadcaster_user_id, moderator_user_id}`: the control user as moderator.
    Moderator,
    /// `{broadcaster_user_id, user_id}`: chat events, as the primary channel's own user.
    ChatUser,
    /// `{user_id}`
    OwnUser,
}

const BROADCASTER: Fields = &[("broadcaster_user_id", "broadcasterId"), ("broadcaster_user_login", "broadcasterName"), ("broadcaster_user_name", "broadcasterDisplayName")];
const USER: Fields = &[("user_id", "userId"), ("user_login", "userName"), ("user_name", "userDisplayName")];
const GOAL: Fields = &[("id", "id"), ("type", "type"), ("current_amount", "currentAmount"), ("target_amount", "targetAmount")];
/// Charity events name the broadcaster without `user`.
const CHARITY_BROADCASTER: Fields = &[("broadcaster_id", "broadcasterId"), ("broadcaster_login", "broadcasterName"), ("broadcaster_name", "broadcasterDisplayName")];
const CHARITY: Fields = &[("charity_name", "charityName"), ("charity_description", "charityDescription"), ("charity_logo", "charityLogo"), ("charity_website", "charityWebsite")];
const HOST: Fields = &[("host_broadcaster_user_id", "hostBroadcasterId"), ("host_broadcaster_user_login", "hostBroadcasterName"), ("host_broadcaster_user_name", "hostBroadcasterDisplayName")];
const POLL: Fields = &[("id", "id"), ("title", "title")];
const HYPE_TRAIN: Fields = &[("id", "id"), ("type", "type"), ("level", "level"), ("total", "total")];
const MODERATOR: Fields = &[("moderator_user_id", "moderatorId"), ("moderator_user_login", "moderatorName"), ("moderator_user_name", "moderatorDisplayName")];

fn text<'a>(event: &'a Value, key: &str) -> &'a str { event[key].as_str().unwrap_or_default() }

/// Defaults of TS `BaseEvent`: `eventLimit = 25`, `eventCooldown = 5`.
const fn event(name: &'static str, config_name: &'static str, kind: &'static str, fields: &'static [Fields],
               dates: Fields, log: fn(&Value) -> String) -> Event {
    Event { name, config_name, kind, notice_type: None, version: "1", limit: 25, cooldown: 5, condition: Condition::Broadcaster, fields, dates, extra: None, log, effect: None, refresh_stream: false, monetization: false, should_handle: None, handler: None }
}

const EVENTS: &[Event] = &[
    Event { version: "2", condition: Condition::Moderator, ..event("Follow", "event_twitch_follow", "channel.follow",
        &[USER, BROADCASTER], &[], |e| format!("follow from {}", text(e, "user_name"))) },
    Event { refresh_stream: true, ..event("StreamOnline", "event_twitch_stream_online", "stream.online",
        &[BROADCASTER, &[("id", "id"), ("type", "type")]], &[("started_at", "startDate")], |_| "stream online".into()) },
    Event { refresh_stream: true, ..event("StreamOffline", "event_twitch_stream_offline", "stream.offline",
        &[BROADCASTER], &[], |_| "stream offline".into()) },
    event("ChannelBan", "event_twitch_channel_ban", "channel.ban",
        &[USER, BROADCASTER, MODERATOR, &[("reason", "reason"), ("is_permanent", "isPermanent")]],
        &[("banned_at", "startDate"), ("ends_at", "endDate")], |_| "channel ban".into()),
    event("ChannelUnban", "event_twitch_channel_unban", "channel.unban",
        &[USER, BROADCASTER, MODERATOR], &[], |_| "channel unban".into()),
    Event { effect: Some(permissions::add_moderator_permission), ..event("ChannelModeratorAdd", "event_twitch_moderator_add", "channel.moderator.add",
        &[BROADCASTER, USER], &[], |_| "moderator added".into()) },
    Event { effect: Some(permissions::remove_moderator_permission), ..event("ChannelModeratorRemove", "event_twitch_moderator_remove", "channel.moderator.remove",
        &[BROADCASTER, USER], &[], |_| "moderator removed".into()) },
    Event { effect: Some(permissions::add_vip_permission), ..event("ChannelVipAdd", "event_twitch_vip_add", "channel.vip.add",
        &[BROADCASTER, USER], &[], |_| "vip added".into()) },
    Event { effect: Some(permissions::remove_vip_permission), ..event("ChannelVipRemove", "event_twitch_vip_remove", "channel.vip.remove",
        &[BROADCASTER, USER], &[], |_| "vip removed".into()) },
    Event { limit: 50, cooldown: 0, condition: Condition::ChatUser, should_handle: Some(chat::message_should_handle), handler: Some(chat::message),
        ..event("Message", chat::MESSAGE_CONFIG, "channel.chat.message", &[], &[], |_| String::new()) },
    Event { limit: 50, cooldown: 0, condition: Condition::ChatUser, handler: Some(chat::message_delete),
        ..event("MessageDelete", "event_twitch_message_delete", "channel.chat.message_delete", &[], &[], |_| String::new()) },
    Event { condition: Condition::Moderator, handler: Some(shield_begin),
        ..event("Shield", "event_twitch_shield_mode_begin", "channel.shield_mode.begin", &[BROADCASTER, MODERATOR], &[("started_at", "startDate")], |_| String::new()) },
    Event { condition: Condition::Moderator, handler: Some(shield_end),
        ..event("ShieldEnd", "event_twitch_shield_mode_end", "channel.shield_mode.end", &[BROADCASTER, MODERATOR], &[("ended_at", "endDate")], |_| String::new()) },
    Event { notice_type: Some(notice::SUB), condition: Condition::ChatUser, handler: Some(notice::sub),
        ..event("Sub", "event_twitch_sub", "channel.chat.notification", &[], &[], |_| String::new()) },
    Event { notice_type: Some(notice::RESUB), condition: Condition::ChatUser, handler: Some(notice::sub),
        ..event("Sub", "event_twitch_sub", "channel.chat.notification", &[], &[], |_| String::new()) },
    Event { notice_type: Some(notice::SUB_GIFT), condition: Condition::ChatUser, should_handle: Some(notice::gift_should_handle), handler: Some(notice::gift),
        ..event("SubGift", "event_twitch_subgift", "channel.chat.notification", &[], &[], |_| String::new()) },
    Event { notice_type: Some(notice::COMMUNITY_SUB_GIFT), condition: Condition::ChatUser, should_handle: Some(notice::community_should_handle), handler: Some(notice::community),
        ..event("CommunitySub", "event_twitch_community_sub", "channel.chat.notification", &[], &[], |_| String::new()) },
    Event { notice_type: Some(notice::RAID), condition: Condition::ChatUser, handler: Some(notice::raid),
        ..event("Raid", "event_twitch_raid", "channel.chat.notification", &[], &[], |_| String::new()) },
    Event { condition: Condition::OwnUser, ..event("UserUpdate", "event_twitch_user_update", "user.update", &[USER], &[], |_| "user update".into()) },
    event("ChannelGoalBegin", "event_twitch_goal_begin", "channel.goal.begin", &[BROADCASTER, GOAL], &[("started_at", "startDate")], |_| "goal begin".into()),
    event("ChannelGoalProgress", "event_twitch_goal_progress", "channel.goal.progress", &[BROADCASTER, GOAL], &[("started_at", "startDate")], |_| "goal progress".into()),
    event("ChannelGoalEnd", "event_twitch_goal_end", "channel.goal.end", &[BROADCASTER, GOAL], &[("started_at", "startDate"), ("ended_at", "endDate")], |_| "goal end".into()),
    Event { extra: Some(channel::charity_amounts), ..event("ChannelCharityDonation", "event_twitch_charity_donation", "channel.charity_campaign.donate",
        &[CHARITY_BROADCASTER, CHARITY, &[("campaign_id", "campaignId"), ("user_id", "donorId"), ("user_login", "donorName"), ("user_name", "donorDisplayName")]], &[], |_| "charity donation".into()) },
    Event { extra: Some(channel::charity_amounts), ..event("ChannelCharityCampaignStart", "event_twitch_charity_campaign_start", "channel.charity_campaign.start",
        &[CHARITY_BROADCASTER, CHARITY, &[("id", "id")]], &[("started_at", "startDate")], |_| "charity campaign start".into()) },
    Event { extra: Some(channel::charity_amounts), ..event("ChannelCharityCampaignProgress", "event_twitch_charity_campaign_progress", "channel.charity_campaign.progress",
        &[CHARITY_BROADCASTER, CHARITY, &[("id", "id")]], &[], |_| "charity campaign progress".into()) },
    Event { extra: Some(channel::charity_amounts), ..event("ChannelCharityCampaignStop", "event_twitch_charity_campaign_stop", "channel.charity_campaign.stop",
        &[CHARITY_BROADCASTER, CHARITY, &[("id", "id")]], &[("stopped_at", "endDate")], |_| "charity campaign stop".into()) },
    Event { version: "2", handler: Some(channel::channel_update), ..event("ChannelUpdateEvent", "event_twitch_channel_update", "channel.update", &[], &[], |_| String::new()) },
    Event { limit: 50, cooldown: 0, notice_type: Some("announcement"), condition: Condition::ChatUser, should_handle: Some(channel::announcement_should_handle), handler: Some(channel::announcement),
        ..event("Announcement", channel::ANNOUNCEMENT_CONFIG, "channel.chat.notification", &[], &[], |_| String::new()) },
    Event { limit: 50, cooldown: 0, notice_type: Some("shared_chat_announcement"), condition: Condition::ChatUser, should_handle: Some(channel::announcement_should_handle), handler: Some(channel::announcement),
        ..event("Announcement", channel::ANNOUNCEMENT_CONFIG, "channel.chat.notification", &[], &[], |_| String::new()) },
    Event { extra: Some(channel::add_participants), handler: Some(channel::shared_chat_session),
        ..event("ChannelSharedChatSession", "event_twitch_sharedchat_start", "channel.shared_chat.begin", &[BROADCASTER, HOST, &[("session_id", "sessionId")]], &[], |_| String::new()) },
    Event { extra: Some(channel::add_participants), handler: Some(channel::shared_chat_session),
        ..event("ChannelSharedChatSession", "event_twitch_sharedchat_start", "channel.shared_chat.update", &[BROADCASTER, HOST, &[("session_id", "sessionId")]], &[], |_| String::new()) },
    Event { handler: Some(channel::shared_chat_end),
        ..event("ChannelSharedChatSessionEnd", "event_twitch_sharedchat_end", "channel.shared_chat.end", &[BROADCASTER, HOST, &[("session_id", "sessionId")]], &[], |_| String::new()) },
    Event { handler: Some(polls::poll_prediction), extra: Some(polls::poll_begin_choices),
        ..event("PollPredictionEvent", "", "channel.poll.begin", &[BROADCASTER, POLL], &[("started_at", "startDate"), ("ends_at", "endDate")], |_| String::new()) },
    Event { handler: Some(polls::poll_prediction), extra: Some(polls::poll_choices),
        ..event("PollPredictionEvent", "", "channel.poll.end", &[BROADCASTER, POLL, &[("status", "status")]], &[("started_at", "startDate"), ("ended_at", "endDate")], |_| String::new()) },
    Event { handler: Some(polls::poll_prediction), extra: Some(polls::prediction_begin_outcomes),
        ..event("PollPredictionEvent", "", "channel.prediction.begin", &[BROADCASTER, POLL], &[("started_at", "startDate"), ("locks_at", "lockDate")], |_| String::new()) },
    Event { handler: Some(polls::poll_prediction), extra: Some(polls::prediction_end_outcomes),
        ..event("PollPredictionEvent", "", "channel.prediction.end", &[BROADCASTER, POLL, &[("status", "status")]], &[("started_at", "startDate"), ("ended_at", "endDate")], |_| String::new()) },
    Event { extra: Some(polls::poll_choices), ..event("PollProgress", "event_twitch_poll_progress", "channel.poll.progress", &[BROADCASTER, POLL], &[("started_at", "startDate"), ("ends_at", "endDate")], |_| "poll progress".into()) },
    Event { extra: Some(polls::prediction_outcomes), ..event("PredictionProgress", "event_twitch_prediction_progress", "channel.prediction.progress", &[BROADCASTER, POLL], &[("started_at", "startDate"), ("locks_at", "lockDate")], |_| "prediction progress".into()) },
    Event { extra: Some(polls::prediction_outcomes), ..event("PredictionLock", "event_twitch_prediction_lock", "channel.prediction.lock", &[BROADCASTER, POLL], &[("started_at", "startDate"), ("locked_at", "lockDate")], |_| "prediction locked".into()) },
    Event { version: "2", handler: Some(hype_train::begin), ..event("ChannelHypeTrainBegin", "event_twitch_hype_train_begin", "channel.hype_train.begin",
        &[BROADCASTER, HYPE_TRAIN, &[("progress", "progress"), ("goal", "goal")]], &[("started_at", "startDate")], |_| String::new()) },
    Event { version: "2", handler: Some(hype_train::progress), ..event("ChannelHypeTrainProgress", "event_twitch_hype_train_progress", "channel.hype_train.progress",
        &[BROADCASTER, HYPE_TRAIN, &[("progress", "progress"), ("goal", "goal")]], &[("started_at", "startDate")], |_| String::new()) },
    Event { version: "2", handler: Some(hype_train::end), ..event("ChannelHypeTrainEnd", "event_twitch_hype_train_end", "channel.hype_train.end",
        &[BROADCASTER, HYPE_TRAIN], &[("started_at", "startDate"), ("ended_at", "endDate")], |_| String::new()) },
    Event { monetization: true, handler: Some(points::redemption), extra: Some(points::redemption_reward),
        ..event("ChannelPointsEvent", "", "channel.channel_points_custom_reward_redemption.add", &[BROADCASTER, USER, &[("id", "id"), ("user_input", "input"), ("status", "status")]], &[], |_| String::new()) },
    Event { monetization: true, handler: Some(points::reward_update), extra: Some(points::reward_limits),
        ..event("ChannelPointEditEvent", "event_twitch_channelpoint_edit", "channel.channel_points_custom_reward.update", &[BROADCASTER, &[("id", "id"), ("title", "title"), ("cost", "cost"), ("prompt", "prompt"),
            ("is_enabled", "isEnabled"), ("is_paused", "isPaused"), ("is_in_stock", "isInStock"), ("background_color", "backgroundColor")]], &[], |_| String::new()) },
    Event { monetization: true, ..event("ChannelAdBreakBegin", "event_twitch_ad_break_begin", "channel.ad_break.begin",
        &[BROADCASTER, &[("requester_user_id", "requesterId"), ("requester_user_login", "requesterName"),
            ("requester_user_name", "requesterDisplayName"), ("duration_seconds", "durationSeconds"), ("is_automatic", "isAutomatic")]],
        &[("started_at", "startDate")], |_| "ad break begin".into()) },
    Event { monetization: true, ..event("Bits", "event_twitch_cheer", "channel.cheer",
        &[USER, BROADCASTER, &[("is_anonymous", "isAnonymous"), ("message", "message"), ("bits", "bits")]], &[],
        |e| format!("{} bits from {}", e["bits"], text(e, "user_name"))) },
];

pub fn subscriptions(broadcaster_id: &str, moderator_id: &str, affiliate_or_partner: bool) -> Vec<Subscription> {
    let mut seen = std::collections::HashSet::new();
    // Events of one kind (notice types) share their subscription.
    EVENTS.iter().filter(|event| affiliate_or_partner || !event.monetization).filter(|event| seen.insert((event.kind, event.version))).map(|event| Subscription {
        kind: event.kind,
        version: event.version,
        condition: match event.condition {
            Condition::Broadcaster => json!({"broadcaster_user_id": broadcaster_id}),
            Condition::Moderator => json!({"broadcaster_user_id": broadcaster_id, "moderator_user_id": moderator_id}),
            // TS passes the primary channel's id as the user (Twurple uses that user's token).
            Condition::ChatUser => json!({"broadcaster_user_id": broadcaster_id, "user_id": broadcaster_id}),
            Condition::OwnUser => json!({"user_id": broadcaster_id}),
        },
    }).collect()
}

/// TS `isAffiliateOrPartner`: monetization events (bits, ads, ...) only exist for those channels.
fn affiliate_or_partner(client: &TwitchClient) -> bool {
    let broadcaster_type = client.primary_channel().and_then(|channel| channel["broadcaster_type"].as_str()).unwrap_or_default().to_lowercase();
    log::regular(&format!("twitch broadcaster type for {}: {}", client.primary_channel_name().unwrap_or_default(),
        if broadcaster_type.is_empty() { "(none)" } else { &broadcaster_type }));
    let monetized = matches!(broadcaster_type.as_str(), "affiliate" | "partner");
    if !monetized {
        log::notice("primary channel is not affiliate/partner - skipping monetization-related Twitch features");
    }
    monetized
}

/// Connects EventSub for the primary channel until the worker drops this session.
pub async fn run(client: std::sync::Arc<TwitchClient>) {
    let Some(broadcaster) = client.primary_channel_id().map(str::to_owned) else {
        log::warn("no primary Twitch channel; skipping EventSub");
        return;
    };
    if let Err(error) = data::update_all(&client).await { log::warn(&format!("could not load Twitch channel data: {error:#}")); }
    sub_months::init().await;
    permissions::register(&client).await;
    crate::category::init(Some(&client)).await;
    crate::overlay::theme::fetch().await;
    crate::overlay::theme::push();
    let monetized = affiliate_or_partner(&client);
    crate::events::register_twitch_entries(monetized);
    // Dropping the session also cancels all its workers on reauthorization.
    let mut tasks = tokio::task::JoinSet::new();
    let (events, mut received) = mpsc::unbounded_channel();
    let subscriptions = subscriptions(&broadcaster, &client.control_user_id, monetized);
    let active_client = client.clone();
    tasks.spawn(async move {
        while let Some(notification) = received.recv().await {
            if !super::is_current(&active_client) { break; }
            dispatch(notification);
        }
    });
    tasks.spawn(super::user_list::keep_fresh());
    tasks.spawn(data::keep_fresh(client.clone()));
    if monetized {
        // A completed rewards sync should leave the session running.
        tasks.spawn(async {
            super::channel_points::sync().await;
            std::future::pending::<()>().await;
        });
    }
    tokio::select! {
        _ = eventsub::run(&client, subscriptions, events) => {}
        result = tasks.join_next() => {
            if let Some(Err(error)) = result { log::warn(&format!("Twitch session worker failed: {error}")); }
        }
    }
    tasks.shutdown().await;
}

/// The event that handles a notification: its kind, and for chat notifications its `notice_type`.
fn find_event(kind: &str, payload: &Value) -> Option<&'static Event> {
    EVENTS.iter().find(|event| event.kind == kind && event.notice_type.is_none_or(|notice| payload["notice_type"] == notice))
}

pub fn dispatch(notification: Notification) {
    // A chat message can be a command as well as a chat message event.
    if notification.kind == "channel.chat.message" {
        super::commands::on_chat_message(&notification.event);
        // Every message counts for the user database (also commands and messages the event skips).
        let message = chat::message_object(&notification.event);
        runtime::spawn(async move { crate::database::users::track_chat_message(&message).await });
    }
    match find_event(&notification.kind, &notification.event) {
        Some(event) => { runtime::spawn(handle_event(event, notification.event)); }
        None => log::debug(&format!("ignoring EventSub event {}", notification.kind)),
    }
}

// --- slots (TS CooldownHelper) --------------------------------------------------

/// How long a handled event waits for its alerts to leave the queue before it gives up its slot
/// (TS `waitUntil(!isEventQueried)`). TS waited 10 minutes for most events but `WAIT_FOREVER` for
/// bits, subs, gifts and raids, which never ended for an event that queued no alert (nothing
/// configured, a cancelled alert) and ate one of the 25 slots until restart: here all stop after 10 minutes.
fn hold_limit() -> Duration {
    #[cfg(test)] { Duration::from_millis(300) }
    #[cfg(not(test))] { Duration::from_secs(600) }
}

/// The uuids of events whose alerts are not done yet (TS `queriedEvents`).
static QUERIED: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn queried() -> std::sync::MutexGuard<'static, Vec<String>> { QUERIED.lock().unwrap_or_else(|e| e.into_inner()) }

/// TS `removeEventFromQuery`: the alerts of the event are gone (or it was removed by hand).
pub fn release(event_uuid: &str) {
    let mut queried = queried();
    if let Some(index) = queried.iter().position(|uuid| uuid == event_uuid) { queried.remove(index); }
}

/// For the tests of other modules: an event that waits for its alerts.
#[cfg(test)]
pub fn hold_for_test(event_uuid: &str) { queried().push(event_uuid.to_owned()); }

pub fn is_queried(event_uuid: &str) -> bool { queried().iter().any(|uuid| uuid == event_uuid) }

/// Waits (checking every 50 ms like `waitUntil`) until the alerts of the event are done, at most `hold_limit`.
async fn wait_for_alerts(event_uuid: &str) {
    let started = tokio::time::Instant::now();
    while is_queried(event_uuid) {
        if started.elapsed() >= hold_limit() {
            log::warn(&format!("event {event_uuid} still has alerts after {} s; giving up its slot", hold_limit().as_secs()));
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

static ACTIVE: OnceLock<Mutex<HashMap<(&'static str, String), usize>>> = OnceLock::new();

/// One of the `limit` concurrent slots of an event/channel; released on drop,
/// even if the handler panics.
struct Slot { name: &'static str, channel: String }

impl Slot {
    fn acquire(name: &'static str, channel: &str, limit: usize) -> Option<Slot> {
        let mut active = ACTIVE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
        let count = active.entry((name, channel.to_owned())).or_default();
        if *count >= limit {
            log::warn(&format!("event limit reached: {name} channel={channel} active={count} limit={limit}"));
            return None;
        }
        *count += 1;
        Some(Slot { name, channel: channel.to_owned() })
    }
}

impl Slot {
    /// Whether the channel has used up the slots of this event (TS `isEventFull`).
    fn is_full(name: &'static str, channel: &str, limit: usize) -> bool {
        let active = ACTIVE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
        let count = active.get(&(name, channel.to_owned())).copied().unwrap_or(0);
        if count >= limit { log::warn(&format!("event limit reached: {name} channel={channel} active={count} limit={limit}")); }
        count >= limit
    }

    /// An extra slot that is not checked against the limit (TS `addEventToCooldown`).
    fn hold(name: &'static str, channel: &str) -> Slot {
        *ACTIVE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner()).entry((name, channel.to_owned())).or_default() += 1;
        Slot { name, channel: channel.to_owned() }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut active = ACTIVE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = active.get_mut(&(self.name, self.channel.clone())) { *count = count.saturating_sub(1); }
    }
}

/// TS `BaseEvent.handleEvent`: limit check, event uuid, run, hold the slot for the cooldown.
async fn handle_event(event: &'static Event, payload: Value) {
    if let Some(should_handle) = event.should_handle
        && !should_handle(payload.clone()).await { return; }
    let channel = ["broadcaster_user_login", "broadcaster_login"].iter().find_map(|key| payload[*key].as_str()).unwrap_or_default().to_owned();
    let Some(_slot) = Slot::acquire(event.name, &channel, event.limit) else { return };
    let event_uuid = format!("{}_{}", event.name, uuid::Uuid::new_v4());
    queried().push(event_uuid.clone());
    if let Err(error) = handle(event, payload, event_uuid.clone()).await {
        log::error(&format!("event {} failed: {error:#}", event.name));
    }
    if event.cooldown > 0 { tokio::time::sleep(Duration::from_secs(event.cooldown)).await; }
    release(&event_uuid);
}

// --- configured events (TS EventHelper.triggerConfiguredEvent) ------------------

/// TS `normalizeEventConfigName`.
pub fn normalize_config_name(name: &str) -> String {
    let collapsed: String = name.split_whitespace().collect::<Vec<_>>().join("_");
    let mut cleaned = String::with_capacity(collapsed.len());
    let mut in_invalid_run = false;
    for c in collapsed.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') { cleaned.push(c); in_invalid_run = false; }
        else if !in_invalid_run { cleaned.push('_'); in_invalid_run = true; }
    }
    cleaned.trim_matches('_').to_owned()
}

/// TS `BaseEvent.triggerConfiguredEvent` interaction name, e.g. `Twitch: follow`.
fn interaction_name(config_name: &str) -> String {
    let name = config_name.strip_prefix("event_twitch_").or_else(|| config_name.strip_prefix("event_")).unwrap_or(config_name);
    format!("Twitch: {}", name.replace('_', " "))
}

/// TS `coerceEventBoolean`.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() == Some(1.0),
        Value::String(text) => matches!(text.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "on"),
        _ => false,
    }
}

/// Template variables of an event (TS `getMacroVariables`): the fields at the top
/// level for `${userDisplayName}` and again under `event` for `${event.userDisplayName}`.
pub fn macro_variables(event: Value, event_uuid: &str) -> Map<String, Value> {
    let mut variables = match &event { Value::Object(fields) => fields.clone(), _ => Map::new() };
    variables.insert("event".into(), event);
    variables.insert("eventUuid".into(), Value::String(event_uuid.to_owned()));
    variables
}

/// Keys whose string values are chat text (TS `EVENT_TEXT_KEYS`).
const TEXT_KEYS: &[&str] = &["message", "messageText", "input", "text", "content", "userInput", "rewardInput", "query"];

/// TS `sanitizeConfiguredEventText`: strips emotes/URLs from the text-like values of the event
/// variables, down to depth 5. `emote_names` are the Twitch emotes of the message, if the event has one.
fn sanitize_text(value: &Value, emote_names: &[String], strip_emotes: bool, strip_urls: bool, depth: usize) -> Value {
    if depth > 5 { return value.clone(); }
    match value {
        Value::Array(items) => Value::Array(items.iter().map(|item| sanitize_text(item, emote_names, strip_emotes, strip_urls, depth + 1)).collect()),
        Value::Object(fields) => Value::Object(fields.iter().map(|(key, current)| {
            let cleaned = match current {
                Value::String(text) if TEXT_KEYS.contains(&key.as_str()) => {
                    let mut text = text.clone();
                    if strip_emotes { text = crate::text::strip_emotes(&text, emote_names); }
                    if strip_urls { text = crate::text::strip_urls_and_normalize_whitespace(&text); }
                    Value::String(text)
                }
                Value::Object(_) | Value::Array(_) => sanitize_text(current, emote_names, strip_emotes, strip_urls, depth + 1),
                other => other.clone(),
            };
            (key.clone(), cleaned)
        }).collect()),
        other => other.clone(),
    }
}

/// TS `shouldSkipMessageLikeConfiguredEventBeforeQuery`: whether the configured filters leave
/// nothing of a chat message (`text` and `fragments`).
pub async fn text_is_empty_after_filters(config_name: &str, message: &Value) -> bool {
    let name = normalize_config_name(config_name);
    let config = if name.is_empty() { None } else { macros::store::get_or_load(&name).await };
    let option = |option: &str| config.as_ref().and_then(|config| config.get(option)).is_some_and(truthy);
    let mut filtered = message["text"].as_str().unwrap_or_default().to_owned();
    if option("strip_emotes") { filtered = crate::text::strip_emotes(&filtered, &crate::text::emote_names(&message["fragments"])); }
    if option("strip_urls") { filtered = crate::text::strip_urls_and_normalize_whitespace(&filtered); }
    filtered.trim().is_empty()
}

/// Runs the macro configured for an event as an interaction.
/// TS `coerceEventBoolean`.
fn coerce_event_boolean(value: &Value) -> bool {
    match value {
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() == Some(1.0),
        Value::String(text) => matches!(text.trim().to_lowercase().as_str(), "true" | "1" | "yes" | "on"),
        _ => false,
    }
}

/// TS `resolveEventBooleanOption`: the macro decides when it has the option, else the asset.
pub fn event_option(macro_config: Option<&Value>, asset_config: Option<&Value>, option: &str) -> bool {
    [macro_config, asset_config].into_iter().flatten().find_map(|config| config.get(option)).is_some_and(coerce_event_boolean)
}

pub async fn trigger_configured_event(config_name: &str, mut variables: Map<String, Value>, interaction_name: Option<String>) {
    let name = normalize_config_name(config_name);
    if name.is_empty() { return; }
    // Before anything is skipped: another bot can react to an event this one has nothing configured for.
    crate::bot2bot::forward_event(&name, &variables);
    let config = macros::store::get_or_load(&name).await;
    let has_macro = config.as_ref().and_then(|config| config["tasks"].as_array()).is_some_and(|tasks| !tasks.is_empty());
    let has_asset = overlay::assets::has_content(&name).await;
    if !has_macro && !has_asset {
        log::regular(&format!("configured event {name} has no macro or asset; skipping"));
        // Nothing will queue an alert, so the event has nothing to wait for (TS waited 10 minutes for it).
        if let Some(uuid) = variables.get("eventUuid").and_then(Value::as_str) { release(uuid); }
        return;
    }
    let asset = if has_asset { overlay::assets::get(&name).await } else { None };
    let (bypass_queue, strip_emotes, strip_urls) = (
        event_option(config.as_ref(), asset.as_ref(), "bypass_interaction_queue"),
        event_option(config.as_ref(), asset.as_ref(), "strip_emotes"),
        event_option(config.as_ref(), asset.as_ref(), "strip_urls"),
    );
    if strip_emotes || strip_urls {
        let emote_names = variables.get("messageParts").map(crate::text::emote_names).unwrap_or_default();
        variables = sanitize_text(&Value::Object(variables), &emote_names, strip_emotes, strip_urls, 0).as_object().cloned().unwrap_or_default();
    }

    let event_uuid = variables.get("eventUuid").filter(|uuid| !uuid.is_null()).map(macros::template::to_js_string)
        .unwrap_or_else(|| format!("{name}_{}", uuid::Uuid::new_v4()));
    variables.insert("eventUuid".into(), Value::String(event_uuid.clone()));
    let uuid = event_uuid.clone();
    let default_interaction_name = format!("Event: {}", name.strip_prefix("event_").unwrap_or(&name).replace('_', " "));
    let estimated_duration = asset.as_ref().and_then(|asset| asset.get("duration")).map(macros::js::to_number).filter(|d| d.is_finite()).unwrap_or(0.0);

    // TS `execute`: user objects are only looked up when the macro tasks or the asset reference them.
    let tasks = if has_macro { config.as_ref().map(|config| config["tasks"].clone()).unwrap_or_default() } else { Value::Null };
    let execute = move |mut variables: Map<String, Value>, interaction: Option<String>| async move {
        if let Some(interaction) = &interaction { variables.insert("interactionUuid".into(), Value::String(interaction.clone())); }
        users::attach_user_variables(&mut variables, &[asset.clone().unwrap_or(Value::Null), tasks]).await;
        if has_macro { macros::trigger(&name, variables.clone()).await; }
        if let Some(asset) = asset.filter(|_| has_asset) {
            match alert_from_asset(&name, &asset, variables, interaction, &event_uuid) {
                Ok(alert) => { overlay::alerts::add(alert); }
                Err(error) => log::warn(&format!("alert of {name} failed: {error:#}")),
            }
        }
    };
    if bypass_queue {
        execute(variables, None).await;
        return;
    }
    let interaction_name = interaction_name.unwrap_or(default_interaction_name);
    interactions::enqueue(interactions::Options {
        uuid: Some(uuid),
        name: interaction_name,
        source: Source::Event,
        user: crate::database::interaction_log::user_of(&variables),
        estimated_duration: if has_asset && !has_macro { estimated_duration } else { 0.0 },
        execute: move |interaction: interactions::queue::Interaction| async move {
            execute(variables, Some(interaction.uuid)).await;
            Ok(())
        },
    });
}

/// The alert an event asset shows: the asset's fields with the event's variables filled in (TS
/// interpolates the JSON text of the fields).
pub fn alert_from_asset(name: &str, asset: &Value, variables: Map<String, Value>, interaction: Option<String>, event_uuid: &str) -> anyhow::Result<Map<String, Value>> {
    let mut fields = Map::new();
    for key in ["sound", "duration", "color", "icon", "message", "video", "lamp_color", "volume", "image", "channel", "wled"] {
        if let Some(value) = asset.get(key) { fields.insert(key.into(), value.clone()); }
    }
    for key in ["start_macros", "idle_macros", "end_macros"] { fields.insert(key.into(), asset.get(key).cloned().unwrap_or_else(|| json!([]))); }
    let filled = macros::template::fill(&serde_json::to_string(&Value::Object(fields))?, &Value::Object(variables.clone()));
    let mut alert: Map<String, Value> = serde_json::from_str(&filled)?;
    alert.insert("asset".into(), json!(name));
    alert.insert("variables".into(), Value::Object(variables));
    if let Some(interaction) = interaction { alert.insert("interaction_uuid".into(), json!(interaction)); }
    alert.insert("event-uuid".into(), json!(event_uuid));
    Ok(alert)
}

// --- events ------------------------------------------------------------------------

/// The event object macros see (`${event.userDisplayName}`), built from Twitch's payload.
fn event_object(event: &Event, payload: &Value) -> Value {
    let mut object = Map::new();
    for (source, target) in event.fields.iter().flat_map(|group| group.iter()) {
        if let Some(value) = payload.get(*source) { object.insert((*target).to_owned(), value.clone()); }
    }
    for (source, target) in event.dates {
        match &payload[*source] {
            Value::String(date) => if let Some(date) = super::data::iso_date(date) { object.insert((*target).to_owned(), Value::String(date)); },
            Value::Null => { object.insert((*target).to_owned(), Value::Null); }
            _ => {}
        }
    }
    if let Some(extra) = event.extra { extra(payload, &mut object); }
    Value::Object(object)
}

/// TS ShieldEvent: the macro runs on its own while Shield Mode is switched to match Twitch.
fn shield_begin(event: &'static Event, payload: Value, event_uuid: String) -> BoxFuture<'static, anyhow::Result<()>> { Box::pin(shield_changed(event, payload, event_uuid, true)) }
fn shield_end(event: &'static Event, payload: Value, event_uuid: String) -> BoxFuture<'static, anyhow::Result<()>> { Box::pin(shield_changed(event, payload, event_uuid, false)) }

async fn shield_changed(event: &'static Event, payload: Value, event_uuid: String, on: bool) -> anyhow::Result<()> {
    let object = event_object(event, &payload);
    runtime::spawn(trigger_configured_event(event.config_name, macro_variables(object, &event_uuid), Some(interaction_name(event.config_name))));
    let client = super::client();
    let result = if on { shield::enable(client.as_deref()).await } else { shield::disable(client.as_deref()).await };
    if let Err(error) = result { log::warn(&format!("could not switch Shield Mode: {error:#}")); }
    Ok(())
}

/// The money systems pay follows and cheers (the other events do it in their own handler).
fn award_rewards(event: &Event, object: &Value) {
    use crate::database::currencies::{event_user, spawn_award, RewardEvent};
    match event.config_name {
        "event_twitch_follow" => spawn_award(event_user(object, "user"), RewardEvent::Follow),
        "event_twitch_cheer" if object["isAnonymous"] != true && macros::js::truthy(&object["userId"]) => {
            spawn_award(event_user(object, "user"), RewardEvent::Bits { bits: object["bits"].as_i64().unwrap_or(0) });
        }
        _ => {}
    }
}

/// The TS `handle()` shared by the ported events.
async fn handle(event: &'static Event, payload: Value, event_uuid: String) -> anyhow::Result<()> {
    if let Some(handler) = event.handler { return handler(event, payload, event_uuid).await; }
    log::regular(&(event.log)(&payload));
    if event.refresh_stream
        && let Some(client) = super::client() {
            data::update_stream(&client).await?;
            data::update_category(&client).await?;
        }
    let object = event_object(event, &payload);
    if let Some(effect) = event.effect
        && let Some(client) = super::client() {
            effect(client.primary_channel_name().unwrap_or_default(), &object);
        }
    if shield::is_active() {
        log::warn("Shield mode active!");
        return Ok(());
    }
    award_rewards(event, &object);
    trigger_configured_event(event.config_name, macro_variables(object, &event_uuid), Some(interaction_name(event.config_name))).await;
    wait_for_alerts(&event_uuid).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_event_waits_until_its_last_alert_leaves_the_queue() {
        let uuid = "hold-alert-test";
        queried().push(uuid.to_owned());
        let mut alert = Map::new();
        alert.insert("event-uuid".into(), json!(uuid));
        alert.insert("duration".into(), json!(60));
        // Not whether it is the first one: other tests use the queue at the same time.
        crate::overlay::alerts::add(alert);
        let waiting = tokio::spawn(async move { let started = tokio::time::Instant::now(); wait_for_alerts(uuid).await; started.elapsed() });
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(!waiting.is_finished(), "the alert is still queued");
        crate::overlay::alerts::remove_by_event_uuid(uuid);
        let waited = waiting.await.unwrap();
        assert!(waited < hold_limit(), "released by the alert, not by the timeout: {waited:?}");
        assert!(!is_queried(uuid));
    }

    #[tokio::test]
    async fn remove_event_frees_an_event_and_a_stuck_one_gives_up_its_slot() {
        let (freed, stuck) = ("hold-manual-test", "hold-stuck-test");
        queried().extend([freed.to_owned(), stuck.to_owned()]);
        let manual = tokio::spawn(async move { wait_for_alerts(freed).await });
        release(freed);
        manual.await.unwrap();
        let started = tokio::time::Instant::now();
        wait_for_alerts(stuck).await;
        assert!(started.elapsed() >= hold_limit(), "waited the whole limit");
        release(stuck);
        wait_for_alerts("never-queried").await; // returns at once
    }

    #[test]
    fn config_names_are_normalized_like_ts() {
        assert_eq!(normalize_config_name("  event twitch  follow "), "event_twitch_follow");
        assert_eq!(normalize_config_name("event/twitch:follow!!"), "event_twitch_follow");
        assert_eq!(normalize_config_name("__a.b-c__"), "a.b-c");
        assert_eq!(normalize_config_name("   "), "");
    }

    #[tokio::test]
    async fn emotes_are_removed_by_their_name_and_words_stay() {
        macros::store::insert("event_test_emote_filter".to_owned(), json!({"name": "event_test_emote_filter", "strip_emotes": true, "tasks": []}));
        let emote = |name: &str| json!({"text": name, "fragments": [{"type": "emote", "text": name}]});
        assert!(text_is_empty_after_filters("event_test_emote_filter", &emote("Hallo5")).await, "Twitch says it is an emote");
        for word in ["PI", "100", "OBS"] {
            assert!(!text_is_empty_after_filters("event_test_emote_filter", &json!({"text": word, "fragments": [{"type": "text", "text": word}]})).await, "{word}");
        }
        let value = json!({"messageText": "PI Hallo5 KEKW 2026", "event": {"messageText": "Hallo5 OK"}});
        assert_eq!(sanitize_text(&value, &["Hallo5".to_owned()], true, false, 0), json!({"messageText": "PI 2026", "event": {"messageText": "OK"}}));
    }

    #[test]
    fn text_filters_only_touch_text_keys_and_nest() {
        let value = json!({"messageText": "hi KEKW https://a.com/x", "userName": "KEKW", "event": {"message": "yo 😀", "count": 3}, "list": [{"input": "<3 ok"}]});
        let cleaned = sanitize_text(&value, &[], true, true, 0);
        assert_eq!(cleaned["messageText"], "hi");
        assert_eq!(cleaned["userName"], "KEKW", "only text-like keys are filtered");
        assert_eq!((&cleaned["event"]["message"], &cleaned["event"]["count"]), (&json!("yo"), &json!(3)));
        assert_eq!(cleaned["list"][0]["input"], "ok");
        assert_eq!(sanitize_text(&value, &[], false, false, 0), value);
    }

    #[test]
    fn interaction_names_drop_the_event_prefixes() {
        assert_eq!(interaction_name("event_twitch_hype_train_begin"), "Twitch: hype train begin");
        assert_eq!(interaction_name("event_other"), "Twitch: other");
    }

    #[test]
    fn option_booleans_follow_ts_coercion() {
        for yes in [json!(true), json!(1), json!(" Yes "), json!("on"), json!("1")] { assert!(truthy(&yes), "{yes}"); }
        for no in [json!(false), json!(0), json!(2), json!("no"), json!(null), json!([])] { assert!(!truthy(&no), "{no}"); }
    }

    fn find(kind: &str) -> &'static Event { EVENTS.iter().find(|event| event.kind == kind).unwrap() }

    #[test]
    fn follow_uses_twurple_property_names() {
        let payload = json!({
            "user_id": "1", "user_login": "viewer", "user_name": "Viewer", "followed_at": "2026-12-20T10:00:00Z",
            "broadcaster_user_id": "2", "broadcaster_user_login": "streamer", "broadcaster_user_name": "Streamer",
        });
        let variables = macro_variables(event_object(find("channel.follow"), &payload), "Follow_x");
        assert_eq!(variables["userDisplayName"], "Viewer");
        assert_eq!(variables["event"]["userName"], "viewer");
        assert_eq!(variables["broadcasterName"], "streamer");
        assert_eq!(variables["eventUuid"], "Follow_x");
        assert!(variables["event"].get("followed_at").is_none(), "raw snake_case fields are not exposed");
    }

    #[test]
    fn ban_dates_are_iso_strings_and_temporary_end_is_kept() {
        let payload = json!({"user_id": "1", "user_login": "a", "user_name": "A", "moderator_user_login": "mod",
            "reason": "spam", "banned_at": "2026-12-20T10:00:00.5Z", "ends_at": null, "is_permanent": true});
        let ban = event_object(find("channel.ban"), &payload);
        assert_eq!(ban["startDate"], "2026-12-20T10:00:00.500Z");
        assert_eq!(ban["endDate"], Value::Null);
        assert_eq!((&ban["moderatorName"], &ban["isPermanent"], &ban["reason"]), (&json!("mod"), &json!(true), &json!("spam")));
    }

    #[test]
    fn cheer_and_ad_break_map_their_extra_fields() {
        let cheer = event_object(find("channel.cheer"), &json!({"user_id": null, "is_anonymous": true, "bits": 100, "message": "hi"}));
        assert_eq!((&cheer["userId"], &cheer["isAnonymous"], &cheer["bits"]), (&Value::Null, &json!(true), &json!(100)));
        assert_eq!((find("channel.cheer").log)(&json!({"bits": 100, "user_name": "Viewer"})), "100 bits from Viewer");
        let ad = event_object(find("channel.ad_break.begin"), &json!({"requester_user_name": "R", "duration_seconds": 60, "started_at": "2026-12-20T10:00:00Z", "is_automatic": false}));
        assert_eq!((&ad["requesterDisplayName"], &ad["durationSeconds"], &ad["startDate"]), (&json!("R"), &json!(60), &json!("2026-12-20T10:00:00.000Z")));
    }

    #[test]
    fn goal_and_charity_events_map_their_twurple_properties() {
        let goal = event_object(find("channel.goal.end"), &json!({"id": "g", "broadcaster_user_id": "1", "broadcaster_user_login": "s", "broadcaster_user_name": "S", "type": "follow",
            "current_amount": 10, "target_amount": 10, "is_achieved": true, "started_at": "2026-12-20T10:00:00Z", "ended_at": "2026-12-20T11:00:00Z"}));
        assert_eq!(goal, json!({"broadcasterId": "1", "broadcasterName": "s", "broadcasterDisplayName": "S", "id": "g", "type": "follow", "currentAmount": 10, "targetAmount": 10,
            "startDate": "2026-12-20T10:00:00.000Z", "endDate": "2026-12-20T11:00:00.000Z"}), "isAchieved and description are not macro fields");
        let donation = event_object(find("channel.charity_campaign.donate"), &json!({"campaign_id": "c", "broadcaster_id": "1", "broadcaster_login": "s", "broadcaster_name": "S", "user_id": "2", "user_login": "d", "user_name": "D",
            "charity_name": "N", "amount": {"value": 500, "decimal_places": 2, "currency": "USD"}}));
        assert_eq!((&donation["broadcasterName"], &donation["donorDisplayName"], &donation["campaignId"], &donation["amount"]["localizedValue"]), (&json!("s"), &json!("D"), &json!("c"), &json!(5)));
        let stop = event_object(find("channel.charity_campaign.stop"), &json!({"id": "c", "stopped_at": "2026-12-20T10:00:00Z"}));
        assert_eq!(stop["endDate"], "2026-12-20T10:00:00.000Z");
    }

    #[test]
    fn poll_and_hype_train_events_map_their_twurple_properties() {
        let poll = event_object(find("channel.poll.progress"), &json!({"id": "p", "broadcaster_user_id": "1", "broadcaster_user_login": "s", "broadcaster_user_name": "S", "title": "T",
            "choices": [{"id": "c", "title": "A", "votes": 4, "channel_points_votes": 1}], "started_at": "2026-12-20T10:00:00Z", "ends_at": "2026-12-20T10:05:00Z"}));
        assert_eq!((&poll["title"], &poll["choices"][0]["totalVotes"], &poll["endDate"]), (&json!("T"), &json!(4), &json!("2026-12-20T10:05:00.000Z")));
        let lock = event_object(find("channel.prediction.lock"), &json!({"id": "x", "outcomes": [], "locked_at": "2026-12-20T10:00:00Z"}));
        assert_eq!((&lock["lockDate"], &lock["outcomes"]), (&json!("2026-12-20T10:00:00.000Z"), &json!([])));
        let train = event_object(find("channel.hype_train.progress"), &json!({"id": "h", "type": "regular", "level": 2, "total": 500, "progress": 100, "goal": 300, "started_at": "2026-12-20T10:00:00Z", "expires_at": "x"}));
        assert_eq!((&train["level"], &train["goal"], &train["type"], train.get("expiryDate")), (&json!(2), &json!(300), &json!("regular"), None));
        assert_eq!(find("channel.hype_train.end").version, "2");
    }

    #[test]
    fn event_kinds_and_config_names_are_unique() {
        for (index, event) in EVENTS.iter().enumerate() {
            for other in &EVENTS[..index] {
                // One kind may serve several events, told apart by their notice type.
                assert!(other.kind != event.kind || (event.notice_type.is_some() && other.notice_type != event.notice_type), "{} and {} cannot be told apart", other.name, event.name);
                // `sub` and `resub` are one TS event; every other name and macro is used once.
                // Events that pick their macro themselves have no config name.
                assert!(other.config_name.is_empty() || event.config_name.is_empty() || (other.name == event.name) == (other.config_name == event.config_name), "{}", event.name);
            }
        }
    }

    #[test]
    fn chat_notifications_share_one_subscription_and_are_routed_by_notice_type() {
        let subscriptions = subscriptions("2", "9", true);
        assert_eq!(subscriptions.iter().filter(|subscription| subscription.kind == "channel.chat.notification").count(), 1);
        let route = |kind: &str, notice: &str| find_event(kind, &json!({"notice_type": notice})).map(|event| event.name);
        assert_eq!(route("channel.chat.notification", "sub"), Some("Sub"));
        assert_eq!(route("channel.chat.notification", "resub"), Some("Sub"));
        assert_eq!(route("channel.chat.notification", "sub_gift"), Some("SubGift"));
        assert_eq!(route("channel.chat.notification", "community_sub_gift"), Some("CommunitySub"));
        assert_eq!(route("channel.chat.notification", "raid"), Some("Raid"));
        assert_eq!(route("channel.chat.notification", "shared_chat_sub"), None, "other notices are not events");
        assert_eq!(route("channel.chat.message", ""), Some("Message"));
        assert_eq!(route("channel.chat.notification", "announcement"), Some("Announcement"));
        assert_eq!(route("channel.chat.notification", "shared_chat_announcement"), Some("Announcement"));
        assert_eq!(route("channel.chat.notification", "unraid"), None);
    }

    #[test]
    fn subscriptions_carry_the_right_conditions() {
        let subscriptions = subscriptions("2", "9", true);
        assert_eq!(subscriptions[0].kind, "channel.follow");
        assert_eq!((subscriptions[0].version, &subscriptions[0].condition), ("2", &json!({"broadcaster_user_id": "2", "moderator_user_id": "9"})));
        assert_eq!(subscriptions[1].condition, json!({"broadcaster_user_id": "2"}));
    }

    #[test]
    fn monetization_events_need_an_affiliate_or_partner_channel() {
        let kinds = |affiliate| subscriptions("2", "9", affiliate).into_iter().map(|s| s.kind).collect::<Vec<_>>();
        assert!(kinds(true).contains(&"channel.cheer") && kinds(true).contains(&"channel.ad_break.begin"));
        assert!(!kinds(false).contains(&"channel.cheer") && !kinds(false).contains(&"channel.ad_break.begin"));
        assert!(kinds(false).contains(&"channel.follow"));
    }

    #[test]
    fn slots_limit_concurrent_events_and_release_on_drop() {
        let first = Slot::acquire("TestEvent", "chan", 2).unwrap();
        let _second = Slot::acquire("TestEvent", "chan", 2).unwrap();
        assert!(Slot::acquire("TestEvent", "chan", 2).is_none());
        assert!(Slot::acquire("TestEvent", "other", 2).is_some(), "limits are per channel");
        drop(first);
        assert!(Slot::acquire("TestEvent", "chan", 2).is_some());
    }

    struct Probe;
    type Hit = (String, Option<String>, Option<String>);
    static HITS: Mutex<Vec<Hit>> = Mutex::new(Vec::new());

    impl crate::abstracts::macro_task::MacroTask for Probe {
        fn channel(&self) -> &'static str { "event_probe" }
        fn handle<'a>(&'a self, _method: &'a str, data: Value, variables: &'a crate::abstracts::macro_task::Variables)
            -> crate::abstracts::macro_task::TaskFuture<'a> {
            Box::pin(async move {
                let text = |key: &str| variables.get(key).and_then(|v| v.as_str().map(str::to_owned));
                HITS.lock().unwrap().push((data["tag"].as_str().unwrap_or_default().to_owned(), text("eventUuid"), text("interactionUuid")));
                Ok(())
            })
        }
    }

    async fn hits_for(tag: &str) -> Vec<(Option<String>, Option<String>)> {
        for _ in 0..100 {
            let found: Vec<_> = HITS.lock().unwrap().iter().filter(|hit| hit.0 == tag).map(|hit| (hit.1.clone(), hit.2.clone())).collect();
            if !found.is_empty() { return found; }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Vec::new()
    }

    fn insert_probe_macro(name: &str, tag: &str, extra: Value) {
        let mut config = json!({"name": name, "tasks": [{"channel": "event_probe", "method": "hit", "data": {"tag": tag}}]});
        if let (Value::Object(config), Value::Object(extra)) = (&mut config, extra) { config.extend(extra); }
        macros::store::insert(name.to_owned(), config);
    }

    #[tokio::test]
    async fn configured_event_runs_its_macro_as_an_interaction() {
        macros::register_task(Probe);
        insert_probe_macro("event_twitch_probe_queued", "queued", json!({}));
        let variables = macro_variables(json!({"userDisplayName": "Viewer"}), "Probe_1");
        trigger_configured_event("event twitch probe_queued", variables, None).await;
        // The interaction uses the event uuid, and the macro sees both uuids.
        assert_eq!(hits_for("queued").await, [(Some("Probe_1".into()), Some("Probe_1".into()))]);
    }

    #[tokio::test]
    async fn bypass_runs_without_an_interaction() {
        macros::register_task(Probe);
        insert_probe_macro("event_twitch_probe_bypass", "bypass", json!({"bypass_interaction_queue": "yes"}));
        trigger_configured_event("event_twitch_probe_bypass", Map::new(), None).await;
        let hits = hits_for("bypass").await;
        assert_eq!(hits.len(), 1);
        assert!(hits[0].0.as_deref().is_some_and(|uuid| uuid.starts_with("event_twitch_probe_bypass_")));
        assert_eq!(hits[0].1, None, "bypassed events have no interaction");
    }
}

#[cfg(test)]
mod asset_tests {
    use super::*;

    #[test]
    fn event_assets_become_alerts_with_the_event_variables_filled_in() {
        let asset = json!({"name": "raid", "file": "raid.yaml", "message": "${user} is here", "duration": 8, "sound": "a.mp3", "wled": {}, "end_macros": ["bye"]});
        let variables = json!({"user": "Bob", "eventUuid": "e1"}).as_object().unwrap().clone();
        let alert = alert_from_asset("event_raid", &asset, variables, Some("i1".into()), "e1").unwrap();
        assert_eq!((alert["message"].clone(), alert["duration"].clone(), alert["asset"].clone(), alert["event-uuid"].clone(), alert["interaction_uuid"].clone()),
            (json!("Bob is here"), json!(8), json!("event_raid"), json!("e1"), json!("i1")));
        assert_eq!((alert["start_macros"].clone(), alert["end_macros"].clone()), (json!([]), json!(["bye"])));
        assert!(alert.get("file").is_none() && alert.get("name").is_none(), "only the alert fields are taken over");
        assert_eq!(alert["variables"]["user"], "Bob");
    }

    #[test]
    fn the_macro_decides_an_option_before_the_asset() {
        let (with, without) = (json!({"strip_urls": "off"}), json!({}));
        assert!(!event_option(Some(&with), Some(&json!({"strip_urls": true})), "strip_urls"));
        assert!(event_option(Some(&without), Some(&json!({"strip_urls": "Yes"})), "strip_urls"));
        assert!(event_option(None, Some(&json!({"bypass_interaction_queue": 1})), "bypass_interaction_queue"));
        assert!(!event_option(None, None, "strip_emotes"));
    }
}
