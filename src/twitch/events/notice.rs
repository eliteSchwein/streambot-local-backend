//! Events of chat notifications (TS events/SubEvent.ts, SubGiftEvent.ts, CommunitySubEvent.ts,
//! RaidEvent.ts). TS got these from the IRC connection of `@twurple/easy-bot`; here they come from
//! EventSub `channel.chat.notification`, told apart by `notice_type`.
//!
//! The event objects hold what TS exposed to macros: the easy-bot getters that pass the
//! `twitchEventKeys` whitelist of `sanitizeMacroValue` (so no `planName`, `isPrime` or `wasGift`).
//! What EventSub cannot tell: the recipient's cumulative months of a gifted sub (IRC
//! `msg-param-months`), so `months` of a gift is the gifted duration.
//!
//! Twurple quirk kept on purpose: `userId` of a gift is the id of whoever sent the notice, the
//! gifter, while `userName`/`userDisplayName` are the recipient's.
use super::*;
use crate::{database::currencies::{event_user, parse_sub_tier, spawn_award, RewardEvent}, macros::template::to_js_string, twitch::{community_gifts, shield, sub_months}};

pub(super) const SUB: &str = "sub";
pub(super) const RESUB: &str = "resub";
pub(super) const SUB_GIFT: &str = "sub_gift";
pub(super) const COMMUNITY_SUB_GIFT: &str = "community_sub_gift";
pub(super) const RAID: &str = "raid";

fn text(value: &Value) -> Value { Value::String(value.as_str().unwrap_or_default().to_owned()) }

/// Twurple's `plan`: `Prime`, or the tier (`1000`, `2000`, `3000`).
fn plan(tier: &Value, is_prime: bool) -> Value { if is_prime { json!("Prime") } else { text(tier) } }

/// `plan` as the logs show it: `1000` -> `1` (TS `parseInt(plan)/1000`), `Prime` stays.
fn plan_label(plan: &Value) -> String {
    let plan = plan.as_str().unwrap_or_default();
    let digits: String = plan.trim_start().chars().take_while(char::is_ascii_digit).collect();
    match digits.parse::<f64>() {
        Ok(number) => to_js_string(&crate::twitch::commands::params::number_value(number / 1000.0)),
        Err(_) => plan.to_owned(),
    }
}

/// The user's own message of a (re)sub; `null` when there is none.
fn user_message(payload: &Value) -> Value {
    payload["message"]["text"].as_str().filter(|text| !text.is_empty()).map_or(Value::Null, Value::from)
}

fn broadcaster(object: &mut Map<String, Value>, payload: &Value) {
    object.insert("broadcasterId".into(), text(&payload["broadcaster_user_id"]));
    object.insert("broadcasterName".into(), text(&payload["broadcaster_user_login"]));
}

fn gifter(object: &mut Map<String, Value>, payload: &Value) {
    let anonymous = payload["chatter_is_anonymous"] == true;
    let field = |key: &str| if anonymous { Value::Null } else { text(&payload[key]) };
    object.insert("gifterId".into(), field("chatter_user_id"));
    object.insert("gifterName".into(), field("chatter_user_login"));
    object.insert("gifterDisplayName".into(), field("chatter_user_name"));
}

/// `sub` and `resub`: the subscriber is the chatter.
fn sub_object(payload: &Value, notice_type: &str) -> Value {
    let (months, streak, tier, prime) = if notice_type == RESUB {
        let resub = &payload["resub"];
        (resub["cumulative_months"].as_u64().unwrap_or(1), resub["streak_months"].clone(), &resub["sub_tier"], resub["is_prime"] == true)
    } else {
        // A new subscription is the first month, whatever `duration_months` (the prepaid length) says.
        (1, Value::Null, &payload["sub"]["sub_tier"], payload["sub"]["is_prime"] == true)
    };
    let mut object = Map::new();
    broadcaster(&mut object, payload);
    object.insert("userId".into(), text(&payload["chatter_user_id"]));
    object.insert("userName".into(), text(&payload["chatter_user_login"]));
    object.insert("userDisplayName".into(), text(&payload["chatter_user_name"]));
    object.insert("months".into(), json!(months));
    object.insert("streak".into(), streak);
    object.insert("plan".into(), plan(tier, prime));
    object.insert("message".into(), user_message(payload));
    Value::Object(object)
}

fn gift_object(payload: &Value) -> Value {
    let gift = &payload["sub_gift"];
    let mut object = Map::new();
    broadcaster(&mut object, payload);
    object.insert("userId".into(), text(&payload["chatter_user_id"]));
    object.insert("userName".into(), text(&gift["recipient_user_login"]));
    object.insert("userDisplayName".into(), text(&gift["recipient_user_name"]));
    gifter(&mut object, payload);
    object.insert("months".into(), json!(gift["duration_months"].as_u64().unwrap_or(1)));
    object.insert("streak".into(), Value::Null);
    object.insert("plan".into(), plan(&gift["sub_tier"], false));
    object.insert("message".into(), Value::Null);
    Value::Object(object)
}

fn community_object(payload: &Value) -> Value {
    let community = &payload["community_sub_gift"];
    let mut object = Map::new();
    broadcaster(&mut object, payload);
    gifter(&mut object, payload);
    object.insert("count".into(), json!(community["total"].as_u64().unwrap_or(0)));
    object.insert("plan".into(), plan(&community["sub_tier"], false));
    Value::Object(object)
}

fn raid_object(payload: &Value) -> Value {
    let raid = &payload["raid"];
    let mut object = Map::new();
    broadcaster(&mut object, payload);
    object.insert("userId".into(), text(&raid["user_id"]));
    object.insert("userName".into(), text(&raid["user_login"]));
    object.insert("userDisplayName".into(), text(&raid["user_name"]));
    object.insert("viewerCount".into(), json!(raid["viewer_count"].as_u64().unwrap_or(0)));
    Value::Object(object)
}

/// The notice type of a `channel.chat.notification` payload.
fn notice_type(payload: &Value) -> &str { payload["notice_type"].as_str().unwrap_or_default() }

fn shield_blocks() -> bool {
    if shield::is_active() { log::warn("Shield mode active!"); }
    shield::is_active()
}

/// Triggers the configured event and waits for its alerts (all of these wait in TS).
async fn trigger(event: &'static Event, object: Value, event_uuid: &str) {
    trigger_configured_event(event.config_name, macro_variables(object, event_uuid), Some(interaction_name(event.config_name))).await;
    super::wait_for_alerts(event_uuid).await;
}

/// TS `SubEvent.handle` (`onSub` and `onResub`).
pub(super) fn sub(event: &'static Event, payload: Value, event_uuid: String) -> BoxFuture<'static, anyhow::Result<()>> {
    Box::pin(async move {
        let object = sub_object(&payload, notice_type(&payload));
        log::regular(&format!("sub from {} in {} month on tier {}", to_js_string(&object["userDisplayName"]), to_js_string(&object["months"]), plan_label(&object["plan"])));
        if !shield::is_active() { spawn_award(event_user(&object, "user"), RewardEvent::Sub { tier: parse_sub_tier(&object["plan"]) }); }
        sub_months::remember(object["userId"].as_str().unwrap_or_default(), object["months"].as_f64().unwrap_or(1.0)).await;
        if shield_blocks() { return Ok(()); }
        trigger(event, object, &event_uuid).await;
        Ok(())
    })
}

/// TS `SubGiftEvent.shouldHandleEvent`: recipients of a gift bomb are covered by its summary.
pub(super) fn gift_should_handle(payload: Value) -> BoxFuture<'static, bool> {
    Box::pin(async move { !community_gifts::is_part_of_bomb(payload["sub_gift"]["community_gift_id"].as_str()).await })
}

/// TS `SubGiftEvent.handle`.
pub(super) fn gift(event: &'static Event, payload: Value, event_uuid: String) -> BoxFuture<'static, anyhow::Result<()>> {
    Box::pin(async move {
        let object = gift_object(&payload);
        log::regular(&format!("sub gift from {} to {} in {} month on tier {}", to_js_string(&object["gifterDisplayName"]), to_js_string(&object["userDisplayName"]),
            to_js_string(&object["months"]), plan_label(&object["plan"])));
        // Single gifts only - community gifts are rewarded in `community`.
        if !shield::is_active() && macros::js::truthy(&object["gifterId"]) {
            spawn_award(event_user(&object, "gifter"), RewardEvent::GiftSub { tier: parse_sub_tier(&object["plan"]), count: 1 });
        }
        // TS also remembered the months here, under the gifter's id (Twurple's `userId` quirk), which
        // stored the gift's months for the wrong person. EventSub does not carry the recipient's months, so nothing is stored.
        if shield_blocks() { return Ok(()); }
        trigger(event, object, &event_uuid).await;
        Ok(())
    })
}

/// TS `CommunitySubEvent.shouldHandleEvent`: a summary of one gift is left to its single recipient event;
/// larger ones are registered so their recipients are not handled as single gifts.
pub(super) fn community_should_handle(payload: Value) -> BoxFuture<'static, bool> {
    Box::pin(async move {
        let community = &payload["community_sub_gift"];
        let total = community["total"].as_u64().unwrap_or(0);
        if total <= 1 { return false; }
        community_gifts::register_summary(community["id"].as_str().unwrap_or_default(), total);
        true
    })
}

/// TS `CommunitySubEvent.handle`.
pub(super) fn community(event: &'static Event, payload: Value, event_uuid: String) -> BoxFuture<'static, anyhow::Result<()>> {
    Box::pin(async move {
        let object = community_object(&payload);
        log::regular(&format!("{} subs gifted from {} on tier {}", to_js_string(&object["count"]), to_js_string(&object["gifterDisplayName"]), plan_label(&object["plan"])));
        if !shield::is_active() && macros::js::truthy(&object["gifterId"]) {
            spawn_award(event_user(&object, "gifter"), RewardEvent::GiftSub { tier: parse_sub_tier(&object["plan"]), count: object["count"].as_i64().unwrap_or(0) });
        }
        if shield_blocks() { return Ok(()); }
        trigger(event, object, &event_uuid).await;
        Ok(())
    })
}

/// TS `RaidEvent.handle`.
pub(super) fn raid(event: &'static Event, payload: Value, event_uuid: String) -> BoxFuture<'static, anyhow::Result<()>> {
    Box::pin(async move {
        let mut object = raid_object(&payload);
        log::regular(&format!("raid from {} with {} viewers", to_js_string(&object["userDisplayName"]), to_js_string(&object["viewerCount"])));
        if shield_blocks() { return Ok(()); }
        spawn_award(event_user(&object, "user"), RewardEvent::Raid { viewers: object["viewerCount"].as_i64().unwrap_or(0) });
        let raider = object["userId"].as_str().unwrap_or_default().to_owned();
        let game_name = match super::super::client() {
            Some(client) => match client.stream_by_user_id(&raider).await {
                Ok(stream) => stream.and_then(|stream| stream["game_name"].as_str().map(str::to_owned)).unwrap_or_default(),
                Err(_) => { log::warn(&format!("failed to fetch raid category for {}", to_js_string(&object["userDisplayName"]))); String::new() }
            },
            None => String::new(),
        };
        object["gameName"] = Value::String(game_name);
        trigger(event, object, &event_uuid).await;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notification(extra: Value) -> Value {
        let mut payload = json!({"broadcaster_user_id": "1", "broadcaster_user_login": "streamer", "broadcaster_user_name": "Streamer",
            "chatter_user_id": "2", "chatter_user_login": "viewer", "chatter_user_name": "Viewer", "chatter_is_anonymous": false, "message": {"text": ""}});
        payload.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        payload
    }

    #[test]
    fn sub_and_resub_objects() {
        let payload = notification(json!({"notice_type": "sub", "sub": {"sub_tier": "2000", "is_prime": false, "duration_months": 3}}));
        assert_eq!(sub_object(&payload, SUB), json!({"broadcasterId": "1", "broadcasterName": "streamer", "userId": "2", "userName": "viewer", "userDisplayName": "Viewer",
            "months": 1, "streak": null, "plan": "2000", "message": null}), "a new sub is month one, not the prepaid length");
        let payload = notification(json!({"notice_type": "resub", "message": {"text": "hi"}, "resub": {"cumulative_months": 14, "streak_months": 6, "sub_tier": "1000", "is_prime": true, "duration_months": 1}}));
        let object = sub_object(&payload, RESUB);
        assert_eq!((&object["months"], &object["streak"], &object["plan"], &object["message"]), (&json!(14), &json!(6), &json!("Prime"), &json!("hi")));
    }

    #[test]
    fn gift_object_keeps_the_twurple_user_quirk() {
        let payload = notification(json!({"notice_type": "sub_gift", "sub_gift": {"duration_months": 1, "recipient_user_id": "9", "recipient_user_login": "lucky", "recipient_user_name": "Lucky", "sub_tier": "1000", "community_gift_id": null}}));
        let object = gift_object(&payload);
        assert_eq!((&object["userId"], &object["userName"], &object["userDisplayName"]), (&json!("2"), &json!("lucky"), &json!("Lucky")), "userId is the gifter's, the names are the recipient's");
        assert_eq!((&object["gifterId"], &object["gifterName"], &object["gifterDisplayName"]), (&json!("2"), &json!("viewer"), &json!("Viewer")));
    }

    #[test]
    fn anonymous_gifters_are_null() {
        let payload = notification(json!({"chatter_is_anonymous": true, "chatter_user_id": "274598607", "community_sub_gift": {"id": "c", "total": 5, "sub_tier": "3000"}}));
        assert_eq!(community_object(&payload), json!({"broadcasterId": "1", "broadcasterName": "streamer", "gifterId": null, "gifterName": null, "gifterDisplayName": null, "count": 5, "plan": "3000"}));
    }

    #[test]
    fn raid_object_uses_the_raiding_channel() {
        let payload = notification(json!({"raid": {"user_id": "7", "user_login": "raider", "user_name": "Raider", "viewer_count": 42}}));
        assert_eq!(raid_object(&payload), json!({"broadcasterId": "1", "broadcasterName": "streamer", "userId": "7", "userName": "raider", "userDisplayName": "Raider", "viewerCount": 42}));
    }

    #[test]
    fn plans_are_labelled_like_the_ts_logs() {
        assert_eq!((plan_label(&json!("1000")).as_str(), plan_label(&json!("3000")).as_str(), plan_label(&json!("Prime")).as_str()), ("1", "3", "Prime"));
        assert_eq!(plan_label(&json!("500")), "0.5");
    }

    #[tokio::test]
    async fn community_summaries_gate_their_recipients() {
        let summary = |total: u64| notification(json!({"community_sub_gift": {"id": "notice_test_bomb", "total": total, "sub_tier": "1000"}}));
        assert!(!community_should_handle(summary(1)).await, "a single gift is handled as its recipient event");
        assert!(community_should_handle(summary(3)).await);
        let recipient = notification(json!({"sub_gift": {"community_gift_id": "notice_test_bomb"}}));
        assert!(!gift_should_handle(recipient).await, "recipients of a bomb are suppressed");
        assert!(gift_should_handle(notification(json!({"sub_gift": {"community_gift_id": null}}))).await);
    }
}
