//! Channel point redemptions and reward edits (TS event_sub/ChannelPointsEvent.ts, ChannelPointEditEvent.ts).
//! A redemption is handled when a config file in `channel_points/` carries the reward's title; the viewer's
//! points are refunded (the redemption is CANCELED, with a whisper) whenever it cannot run.
use super::*;
use crate::{database::users::UserIdentity, locale::translate, twitch::{access, channel_points, shield, channel_points::api::update_status}};
use std::{collections::HashMap, sync::LazyLock, time::Instant};

const DUPLICATE_TTL: Duration = Duration::from_secs(30 * 60);
const ERROR_WHISPER: &str = "Deine Kanalpunkte wurden dir zurück gegeben weil ein Fehler aufgetreten ist.";

/// Redemptions seen lately: EventSub can deliver the same one twice.
static PROCESSED: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Default::default);

/// `true` for a redemption that is new; remembers it.
fn first_time(id: &str, now: Instant) -> bool {
    let mut processed = PROCESSED.lock().unwrap_or_else(|e| e.into_inner());
    processed.retain(|_, at| now.duration_since(*at) <= DUPLICATE_TTL);
    processed.insert(id.to_owned(), now).is_none()
}

/// Rewards of a redemption (`rewardId`, `rewardTitle`, `rewardCost`, `rewardPrompt`).
pub(super) fn redemption_reward(payload: &Value, object: &mut Map<String, Value>) {
    let reward = &payload["reward"];
    for (source, target) in [("id", "rewardId"), ("title", "rewardTitle"), ("cost", "rewardCost"), ("prompt", "rewardPrompt")] {
        object.insert(target.into(), reward.get(source).cloned().unwrap_or(Value::Null));
    }
}

/// `maxRedemptionsPerStream`, `maxRedemptionsPerUserPerStream` and `globalCooldown`: the value, or `null` when off.
pub(super) fn reward_limits(payload: &Value, object: &mut Map<String, Value>) {
    for (source, key, target) in [("max_per_stream", "value", "maxRedemptionsPerStream"), ("max_per_user_per_stream", "value", "maxRedemptionsPerUserPerStream"), ("global_cooldown", "seconds", "globalCooldown")] {
        let setting = &payload[source];
        object.insert(target.into(), if setting["is_enabled"] == json!(true) { setting[key].clone() } else { Value::Null });
    }
}

struct Redemption<'a> { payload: &'a Value, user: &'a str, broadcaster: &'a str }

impl<'a> Redemption<'a> {
    fn new(payload: &'a Value) -> Self { Self { payload, user: text(payload, "user_login"), broadcaster: text(payload, "broadcaster_user_login") } }

    fn title(&self) -> &str { self.payload["reward"]["title"].as_str().unwrap_or_default() }

    /// The viewer is told, unless they are the broadcaster themselves.
    async fn whisper(&self, message: &str) {
        if self.broadcaster == self.user { return; }
        if let Some(client) = super::super::client() { client.send_dm(self.user, message, None).await; }
    }

    /// TS `updateRedemptionStatus`: `false` when Twitch no longer lets the redemption change.
    async fn set_status(&self, status: &str) -> anyhow::Result<bool> {
        let current = text(self.payload, "status").to_uppercase();
        let id = text(self.payload, "id");
        if !current.is_empty() && current != "UNFULFILLED" {
            log::regular(&format!("skip channel point status update {} ({id}): already {current}", self.title()));
            return Ok(false);
        }
        let Some(client) = super::super::client() else { anyhow::bail!("twitch is not connected") };
        match update_status(&client, text(self.payload, "broadcaster_user_id"), text(&self.payload["reward"], "id"), id, status).await {
            Ok(()) => Ok(true),
            // Only an UNFULFILLED redemption can be changed: a duplicate delivery or another client got there first.
            Err(error) if { let message = format!("{error:#}"); message.contains("HTTP 404") && (message.contains("weren't marked as UNFULFILLED") || message.contains("were not found")) } => {
                log::warn(&format!("skip channel point status update {} ({id}) -> {status}: redemption is already resolved or unavailable", self.title()));
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    /// Refunds the points with a whisper to `message`.
    async fn deny(&self, whisper: &str, reason: &str) {
        self.whisper(whisper).await;
        log::warn(&format!("channel point denied for {} {reason}", self.user));
        self.cancel().await;
    }

    async fn cancel(&self) {
        if let Err(error) = self.set_status("CANCELED").await { log::error(&format!("channel point status update failed: {error:#}")); }
    }

    async fn deny_configured(&self, reason: &str) {
        self.deny(ERROR_WHISPER, &format!("because {reason}!")).await;
    }
}

/// TS `ChannelPointsEvent.handle`
pub(super) fn redemption(event: &'static Event, payload: Value, _event_uuid: String) -> BoxFuture<'static, anyhow::Result<()>> {
    Box::pin(async move {
        // TS made its own plain uuid here, not the `ChannelPointsEvent_` one of the base event.
        let event_uuid = uuid::Uuid::new_v4().to_string();
        let redemption = Redemption::new(&payload);
        if !first_time(text(&payload, "id"), Instant::now()) {
            log::warn(&format!("ignore duplicate channel point redemption {} ({}) from {}", text(&payload, "id"), redemption.title(), redemption.user));
            return Ok(());
        }
        if shield::is_active() {
            redemption.deny("Deine Kanalpunkte wurden dir zurück gegeben weil der Schild Modus aktiv ist.", "because shield mode is active!").await;
            return Ok(());
        }
        if Slot::is_full(event.name, redemption.broadcaster, event.limit) {
            redemption.whisper("Deine Kanalpunkte wurden dir zurück gegeben weil aktuell die Punkte Warteschlange voll ist.").await;
            log::warn(&format!("channel point denied for {} because global spam protection is active!", redemption.user));
            redemption.cancel().await;
            return Ok(());
        }
        // Only points with a config file are handled; the others belong to somebody else.
        let Some(point) = channel_points::configured_by_label(redemption.title()).await else { return Ok(()) };
        configured(event, &redemption, &event_uuid, &point).await;
        Ok(())
    })
}

async fn configured(event: &'static Event, redemption: &Redemption<'_>, event_uuid: &str, point: &Value) {
    let mut hold = None;
    if let Err(error) = run_configured(event, redemption, event_uuid, point, &mut hold).await {
        drop(hold);
        redemption.whisper(ERROR_WHISPER).await;
        log::error(&format!("channel point denied for {} because of a exception:", redemption.user));
        log::error(&format!("{error:#}"));
        redemption.cancel().await;
    }
}

async fn run_configured(event: &'static Event, redemption: &Redemption<'_>, event_uuid: &str, point: &Value, hold: &mut Option<Slot>) -> anyhow::Result<()> {
    let payload = redemption.payload;
    let primary = super::super::client().and_then(|client| client.primary_channel_id().map(str::to_owned)).unwrap_or_default();
    let allowed = access::check(super::super::client().as_deref(), access::Check { user_id: text(payload, "user_id"), user_name: redemption.user, channel_name: redemption.broadcaster,
        broadcaster_id: &primary, badge_info: None, requirements: point }).await;
    if !allowed.allowed {
        let data = &allowed.data;
        let message = translate(&format!("eligibility.{}", allowed.code.unwrap_or("user_not_found")), &[
            ("duration", access::format_duration(data["required_seconds"].as_f64().unwrap_or(0.0))),
            ("months", data["required_months"].as_f64().map_or(0, |months| months as i64).to_string()),
            ("tier", access::format_sub_tier(data["required_tier"].as_u64().unwrap_or(1000)).to_owned()),
        ]);
        redemption.whisper(&message).await;
        log::warn(&format!("channel point denied for {}: {}", redemption.user, allowed.code.unwrap_or("user_not_found")));
        redemption.cancel().await;
        return Ok(());
    }

    let (asset, macro_name) = (point["asset"].as_str().unwrap_or_default(), point["macro"].as_str().unwrap_or_default());
    if asset.is_empty() && macro_name.is_empty() {
        redemption.deny_configured("file channel point asset and macro are missing").await;
        return Ok(());
    }
    let asset_config = if asset.is_empty() { None } else { crate::overlay::assets::get(asset).await };
    if !asset.is_empty() && asset_config.is_none() {
        redemption.deny_configured(&format!("file channel point asset was not found: {asset}")).await;
        return Ok(());
    }

    let auto_accept = point["auto_accept"] == json!(true);
    if !auto_accept { *hold = Some(Slot::hold(event.name, redemption.broadcaster)); }

    let mut input = payload["user_input"].as_str().unwrap_or_default().to_owned();
    if point["strip_emotes"] == json!(true) { input = crate::text::strip_emotes(&input, &[]); }
    if point["strip_urls"] == json!(true) { input = crate::text::strip_urls_and_normalize_whitespace(&input); }
    let object = event_object(event, payload);
    let mut variables = Map::from_iter([("channelPoint".to_owned(), json!({"title": redemption.title(), "userId": text(payload, "user_id"), "userName": redemption.user,
        "userDisplayName": text(payload, "user_name"), "broadcasterName": redemption.broadcaster, "input": input}))]);
    variables.extend(macro_variables(object, event_uuid));

    if !macro_name.is_empty() && macros::store::get_or_load(macro_name).await.is_none() {
        *hold = None;
        redemption.deny_configured(&format!("file channel point macro was not found: {macro_name}")).await;
        return Ok(());
    }

    let (macro_name, asset_name, uuid) = (macro_name.to_owned(), asset.to_owned(), event_uuid.to_owned());
    let run = move |interaction_uuid: Option<String>| {
        let mut variables = variables;
        async move {
            if let Some(uuid) = &interaction_uuid { variables.insert("interactionUuid".into(), Value::String(uuid.clone())); }
            // Only an asset that shows or plays something is an alert.
            if let Some(Value::Object(config)) = asset_config.filter(|config| ["video", "sound", "image", "message"].iter().any(|key| config.get(*key).is_some_and(crate::macros::js::truthy))) {
                crate::twitch::users::attach_user_variables(&mut variables, &[Value::Object(config.clone())]).await;
                let mut alert = config;
                alert.insert("asset".into(), Value::String(asset_name));
                alert.insert("variables".into(), Value::Object(variables.clone()));
                if let Some(uuid) = interaction_uuid { alert.insert("interaction_uuid".into(), Value::String(uuid)); }
                alert.insert("event-uuid".into(), Value::String(uuid));
                crate::overlay::alerts::add(alert);
            }
            if !macro_name.is_empty() { macros::trigger(&macro_name, variables).await; }
        }
    };
    if point["bypass_interaction_queue"] == json!(true) {
        run(None).await;
    } else {
        interactions::enqueue(interactions::Options {
            uuid: Some(event_uuid.to_owned()),
            name: format!("Channel Point: {}", redemption.title()),
            source: Source::ChannelPoint,
            user: Some(UserIdentity { id: text(payload, "user_id").to_owned(), login: redemption.user.to_owned(), display_name: text(payload, "user_name").to_owned() }),
            estimated_duration: 0.0,
            execute: move |interaction: interactions::queue::Interaction| async move { run(Some(interaction.uuid)).await; Ok(()) },
        });
    }
    log::regular(&format!("channel point redeemed by {}: {} {}", redemption.user, redemption.title(), text(payload, "user_input")));

    if auto_accept {
        redemption.set_status("FULFILLED").await?;
        return Ok(());
    }
    tokio::time::sleep(Duration::from_secs(event.cooldown)).await;
    *hold = None;
    Ok(())
}

/// TS `ChannelPointEditEvent.handle`: the panel follows the reward, then the configured macro runs.
pub(super) fn reward_update(event: &'static Event, payload: Value, event_uuid: String) -> BoxFuture<'static, anyhow::Result<()>> {
    Box::pin(async move {
        let object = event_object(event, &payload);
        if let Some(id) = object["id"].as_str() { channel_points::set_active(id, object["isEnabled"] == json!(true)); }
        trigger_configured_event(event.config_name, macro_variables(object, &event_uuid), Some(interaction_name(event.config_name))).await;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_redemption_is_only_new_once_within_the_window() {
        let now = Instant::now();
        assert!(first_time("r-test-1", now));
        assert!(!first_time("r-test-1", now + Duration::from_secs(60)));
        assert!(first_time("r-test-1", now + DUPLICATE_TTL + Duration::from_secs(61)), "forgotten after 30 minutes");
    }

    #[test]
    fn reward_fields_and_limits() {
        let mut object = Map::new();
        redemption_reward(&json!({"reward": {"id": "r", "title": "Hug", "cost": 100, "prompt": "p", "extra": 1}}), &mut object);
        assert_eq!(Value::Object(object), json!({"rewardId": "r", "rewardTitle": "Hug", "rewardCost": 100, "rewardPrompt": "p"}));
        let mut limits = Map::new();
        reward_limits(&json!({"max_per_stream": {"is_enabled": true, "value": 5}, "max_per_user_per_stream": {"is_enabled": false, "value": 9}, "global_cooldown": {"is_enabled": true, "seconds": 30}}), &mut limits);
        assert_eq!(Value::Object(limits), json!({"maxRedemptionsPerStream": 5, "maxRedemptionsPerUserPerStream": null, "globalCooldown": 30}));
    }
}
