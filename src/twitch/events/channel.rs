//! Channel level events with their own handling (TS event_sub/ChannelUpdateEvent.ts,
//! AnnouncementEvent.ts, ChannelSharedChatSession.ts, ChannelSharedChatSessionEnd.ts).
use super::*;
use crate::twitch::{commands::params::number_value, permissions};
use std::sync::atomic::{AtomicU64, Ordering};

/// The category the channel is known to be in (TS GameHelper `currentGameId`); 0 when unknown.
/// PORT-LINK(overlay): GameHelper owns this in TS and changes it when the theme is applied.
static CURRENT_GAME: AtomicU64 = AtomicU64::new(0);

/// Called once the channel data is loaded.
pub(super) fn remember_current_game() {
    let id = super::data::cached_category().and_then(|category| category["id"].as_str().and_then(parse_int)).unwrap_or(0);
    CURRENT_GAME.store(id, Ordering::SeqCst);
}

/// JS `Number.parseInt(text)` for ids: the leading digits, `None` for NaN.
fn parse_int(text: &str) -> Option<u64> {
    let digits: String = text.trim_start().chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

fn text(value: &Value) -> Value { Value::String(value.as_str().unwrap_or_default().to_owned()) }

fn null_if_empty(value: &Value) -> Value { value.as_str().filter(|text| !text.is_empty()).map_or(Value::Null, Value::from) }

/// The box art of a Helix game at the size the overlay uses (TS `enrichCategoryEvent`).
fn category_image(box_art_url: &str) -> String { box_art_url.replacen("{width}", "600", 1).replacen("{height}", "800", 1) }

/// The event of `channel.update`: the fields TS copies explicitly, plus `previousCategoryId` when known.
fn channel_update_object(payload: &Value, old_game: u64) -> Value {
    let mut object = Map::new();
    for (source, target) in [("broadcaster_user_id", "broadcasterId"), ("broadcaster_user_login", "broadcasterName"), ("broadcaster_user_name", "broadcasterDisplayName"),
        ("category_id", "categoryId"), ("category_name", "categoryName"), ("title", "streamTitle"), ("language", "streamLanguage"), ("is_mature", "isMature")] {
        if let Some(value) = payload.get(source) { object.insert(target.into(), value.clone()); }
    }
    if old_game != 0 { object.insert("previousCategoryId".into(), json!(old_game)); }
    Value::Object(object)
}

/// TS `ChannelUpdateEvent.handle`: only a change of category runs the event.
pub(super) fn channel_update(event: &'static Event, payload: Value, event_uuid: String) -> BoxFuture<'static, anyhow::Result<()>> {
    Box::pin(async move {
        // PORT-LINK(overlay): `void updateAdData()` (SchedulerHelper) refreshes the ad schedule.
        let client = super::super::client();
        if let Some(client) = &client {
            super::data::update_stream(client).await?;
            super::data::update_category(client).await?;
        }
        let old_game = CURRENT_GAME.load(Ordering::SeqCst);
        let new_game = payload["category_id"].as_str().and_then(parse_int);
        if new_game == Some(old_game) { return Ok(()); }
        log::notice(&format!("game change ({old_game} -> {}) detected, load assets for {}", payload["category_id"].as_str().unwrap_or("undefined"), payload["category_name"].as_str().unwrap_or("undefined")));

        let mut object = channel_update_object(&payload, old_game);
        if let (Some(client), Some(id)) = (&client, payload["category_id"].as_str().filter(|id| !id.is_empty())) {
            match client.game_by_id(id).await {
                Ok(game) => if let Some(url) = game.as_ref().and_then(|game| game["box_art_url"].as_str()).filter(|url| !url.is_empty()) { object["categoryImage"] = Value::String(category_image(url)); },
                Err(_) => log::notice(&format!("failed to load category image for {} ({id})", payload["category_name"].as_str().unwrap_or_default())),
            }
        }
        // PORT-LINK(overlay): `syncTwitchCategory` (CategoryLibraryHelper) applies theme, media, channel points and OBS
        // for the new category before the macro runs.
        CURRENT_GAME.store(new_game.unwrap_or(0), Ordering::SeqCst);
        trigger_configured_event(event.config_name, macro_variables(object, &event_uuid), Some(interaction_name(event.config_name))).await;
        Ok(())
    })
}

pub(super) const ANNOUNCEMENT_CONFIG: &str = "event_twitch_announcement";

/// TS `AnnouncementEvent.shouldHandleEvent`.
pub(super) fn announcement_should_handle(payload: Value) -> BoxFuture<'static, bool> {
    Box::pin(async move {
        if text_is_empty_after_filters(ANNOUNCEMENT_CONFIG, payload["message"]["text"].as_str().unwrap_or_default()).await {
            log::regular("skip Twitch announcement event after text filters produced empty content");
            return false;
        }
        true
    })
}

/// The event object of an announcement, as built by `AnnouncementEvent.handle`.
fn announcement_object(payload: &Value) -> Value {
    let chatter_name = text(&payload["chatter_user_login"]);
    let display_name = if payload["chatter_user_name"].is_null() { chatter_name.clone() } else { text(&payload["chatter_user_name"]) };
    let source = |key: &str| if payload[key].is_null() { Value::Null } else { payload[key].clone() };
    json!({
        "type": payload["notice_type"],
        "messageId": text(&payload["message_id"]),
        "messageText": text(&payload["message"]["text"]),
        "messageParts": payload["message"]["fragments"].as_array().map_or(json!([]), |parts| json!(parts)),
        "chatterId": text(&payload["chatter_user_id"]),
        "chatterName": chatter_name,
        "chatterDisplayName": display_name,
        "userId": text(&payload["chatter_user_id"]),
        "userName": chatter_name,
        "userDisplayName": display_name,
        "broadcasterId": text(&payload["broadcaster_user_id"]),
        "broadcasterName": text(&payload["broadcaster_user_login"]),
        "broadcasterDisplayName": text(&payload["broadcaster_user_name"]),
        "color": null_if_empty(&payload["color"]),
        "announcementColor": null_if_empty(&payload[payload["notice_type"].as_str().unwrap_or("announcement")]["color"]),
        "badges": super::chat::badges(&payload["badges"]),
        "sourceBroadcasterId": source("source_broadcaster_user_id"),
        "sourceBroadcasterName": source("source_broadcaster_user_login"),
        "sourceBroadcasterDisplayName": source("source_broadcaster_user_name"),
        "sourceMessageId": source("source_message_id"),
        "isSourceOnly": source("is_source_only"),
    })
}

/// TS `AnnouncementEvent.handle` (also for announcements of a shared chat).
pub(super) fn announcement(event: &'static Event, payload: Value, event_uuid: String) -> BoxFuture<'static, anyhow::Result<()>> {
    Box::pin(async move {
        let object = announcement_object(&payload);
        let who = ["userDisplayName", "userName", "userId"].iter().filter_map(|key| object[*key].as_str().filter(|name| !name.is_empty())).next().unwrap_or("unknown");
        log::regular(&format!("chat announcement from {who}: {}", object["messageText"].as_str().unwrap_or_default()));
        trigger_configured_event(event.config_name, macro_variables(object, &event_uuid), Some(interaction_name(event.config_name))).await;
        Ok(())
    })
}

/// Participants of a shared chat session, as Twurple lists them.
fn participants(payload: &Value) -> Option<Vec<Value>> {
    Some(payload["participants"].as_array()?.iter().map(|participant| json!({
        "broadcasterId": text(&participant["broadcaster_user_id"]),
        "broadcasterName": text(&participant["broadcaster_user_login"]),
        "broadcasterDisplayName": text(&participant["broadcaster_user_name"]),
    })).collect())
}

/// Adds `participants` to the event object (`extra` of the shared chat events).
pub(super) fn add_participants(payload: &Value, object: &mut Map<String, Value>) {
    if let Some(list) = participants(payload) { object.insert("participants".into(), Value::Array(list)); }
}

/// TS `ChannelSharedChatSession.handle` (begin and update): the participants' moderators may moderate here.
pub(super) fn shared_chat_session(event: &'static Event, payload: Value, event_uuid: String) -> BoxFuture<'static, anyhow::Result<()>> {
    Box::pin(async move {
        let Some(list) = participants(&payload) else { log::warn("no participants found in shared chat session"); return Ok(()) };
        if let Some(client) = super::super::client() {
            let primary = client.primary_channel_name().unwrap_or_default().to_owned();
            for participant in &list {
                permissions::add_moderators_from_external(&client, &primary, participant["broadcasterName"].as_str().unwrap_or_default()).await;
            }
        }
        let object = event_object(event, &payload);
        trigger_configured_event(event.config_name, macro_variables(object, &event_uuid), Some(interaction_name(event.config_name))).await;
        Ok(())
    })
}

/// TS `ChannelSharedChatSessionEnd.handle`: back to our own moderators.
pub(super) fn shared_chat_end(event: &'static Event, payload: Value, event_uuid: String) -> BoxFuture<'static, anyhow::Result<()>> {
    Box::pin(async move {
        if let Some(client) = super::super::client() {
            permissions::reset_channel(&client, client.primary_channel_name().unwrap_or_default()).await;
        }
        let object = event_object(event, &payload);
        trigger_configured_event(event.config_name, macro_variables(object, &event_uuid), Some(interaction_name(event.config_name))).await;
        Ok(())
    })
}

/// Twurple's `EventSubChannelCharityAmount`, which TS macros saw as `{}`; the readable parts are kept here.
pub(super) fn charity_amounts(payload: &Value, object: &mut Map<String, Value>) {
    for (source, target) in [("amount", "amount"), ("current_amount", "currentAmount"), ("target_amount", "targetAmount")] {
        let amount = &payload[source];
        if !amount.is_object() { continue; }
        let (value, places) = (amount["value"].as_f64().unwrap_or(0.0), amount["decimal_places"].as_i64().unwrap_or(0));
        object.insert(target.into(), json!({"value": amount["value"], "decimalPlaces": amount["decimal_places"], "localizedValue": number_value(value / 10f64.powi(places as i32)), "currency": amount["currency"]}));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_parse_like_parse_int() {
        assert_eq!((parse_int("33214"), parse_int(" 12ab"), parse_int(""), parse_int("x1")), (Some(33214), Some(12), None, None));
    }

    #[test]
    fn category_images_use_the_overlay_size() {
        assert_eq!(category_image("https://x/boxart/1-{width}x{height}.jpg"), "https://x/boxart/1-600x800.jpg");
    }

    #[test]
    fn channel_update_copies_named_fields() {
        let payload = json!({"broadcaster_user_id": "1", "broadcaster_user_login": "s", "broadcaster_user_name": "S", "title": "T", "language": "de", "category_id": "5", "category_name": "G", "is_mature": false,
            "content_classification_labels": ["x"]});
        let object = channel_update_object(&payload, 7);
        assert_eq!(object, json!({"broadcasterId": "1", "broadcasterName": "s", "broadcasterDisplayName": "S", "categoryId": "5", "categoryName": "G", "streamTitle": "T", "streamLanguage": "de", "isMature": false, "previousCategoryId": 7}));
        assert!(channel_update_object(&payload, 0).get("previousCategoryId").is_none(), "an unknown previous category is left out");
    }

    #[test]
    fn announcements_fall_back_like_ts() {
        let payload = json!({"notice_type": "announcement", "message_id": "m", "message": {"text": "hi", "fragments": []}, "chatter_user_id": "2", "chatter_user_login": "viewer", "chatter_user_name": "Viewer",
            "broadcaster_user_id": "1", "broadcaster_user_login": "s", "broadcaster_user_name": "S", "color": "", "announcement": {"color": "BLUE"}, "badges": [{"set_id": "moderator", "id": "1", "info": ""}]});
        let object = announcement_object(&payload);
        assert_eq!((&object["type"], &object["messageText"], &object["color"], &object["announcementColor"], &object["badges"]), (&json!("announcement"), &json!("hi"), &Value::Null, &json!("BLUE"), &json!({"moderator": "1"})));
        assert_eq!((&object["sourceBroadcasterId"], &object["isSourceOnly"]), (&Value::Null, &Value::Null));
        let shared = json!({"notice_type": "shared_chat_announcement", "shared_chat_announcement": {"color": "ORANGE"}, "source_broadcaster_user_id": "9", "is_source_only": false});
        let object = announcement_object(&shared);
        assert_eq!((&object["announcementColor"], &object["sourceBroadcasterId"], &object["isSourceOnly"]), (&json!("ORANGE"), &json!("9"), &json!(false)));
    }

    #[test]
    fn participants_map_to_twurple_names() {
        let payload = json!({"participants": [{"broadcaster_user_id": "3", "broadcaster_user_login": "guest", "broadcaster_user_name": "Guest"}]});
        let mut object = Map::new();
        add_participants(&payload, &mut object);
        assert_eq!(object["participants"], json!([{"broadcasterId": "3", "broadcasterName": "guest", "broadcasterDisplayName": "Guest"}]));
        assert!(participants(&json!({})).is_none());
    }

    #[test]
    fn charity_amounts_expose_value_and_localized_value() {
        let mut object = Map::new();
        charity_amounts(&json!({"amount": {"value": 1550, "decimal_places": 2, "currency": "EUR"}, "target_amount": {"value": 100000, "decimal_places": 2, "currency": "EUR"}}), &mut object);
        assert_eq!(object["amount"], json!({"value": 1550, "decimalPlaces": 2, "localizedValue": 15.5, "currency": "EUR"}));
        assert_eq!(object["targetAmount"]["localizedValue"], 1000);
        assert!(object.get("currentAmount").is_none());
    }
}
