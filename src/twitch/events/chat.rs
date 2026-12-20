//! Chat events (TS event_sub/MessageEvent.ts, MessageDeleteEvent.ts).
use super::*;
use crate::twitch::message_links;

/// TS `MessageEvent.shouldHandleEvent`: messages the configured filters leave empty are skipped
/// before they use up a slot.
pub(super) fn message_should_handle(payload: Value) -> BoxFuture<'static, bool> {
    Box::pin(async move {
        let text = payload["message"]["text"].as_str().unwrap_or_default();
        if text_is_empty_after_filters(MESSAGE_CONFIG, text).await {
            log::regular("skip Twitch message event after text filters produced empty content");
            return false;
        }
        true
    })
}

pub(super) const MESSAGE_CONFIG: &str = "event_twitch_message";

fn null_if_missing(value: &Value) -> Value { if value.is_null() { Value::Null } else { value.clone() } }

/// `{set_id: id}` of a badge list, like Twurple's `badges`.
pub(super) fn badges(list: &Value) -> Value {
    Value::Object(list.as_array().into_iter().flatten()
        .filter_map(|badge| Some((badge["set_id"].as_str()?.to_owned(), badge["id"].clone()))).collect())
}

/// The event object of the Message event: Twurple's properties plus the generic user aliases.
pub(super) fn message_object(payload: &Value) -> Value {
    let reply = &payload["reply"];
    let text = |value: &Value| Value::String(value.as_str().unwrap_or_default().to_owned());
    let chatter_name = text(&payload["chatter_user_login"]);
    // TS: `String(chatterDisplayName ?? chatterName ?? "")`
    let chatter_display_name = if payload["chatter_user_name"].is_null() { chatter_name.clone() } else { text(&payload["chatter_user_name"]) };
    json!({
        "messageId": text(&payload["message_id"]),
        "messageText": text(&payload["message"]["text"]),
        "messageType": null_if_missing(&payload["message_type"]),
        "messageParts": payload["message"]["fragments"].as_array().map(|parts| json!(parts)).unwrap_or(json!([])),
        "chatterId": text(&payload["chatter_user_id"]),
        "chatterName": chatter_name,
        "chatterDisplayName": chatter_display_name,
        // Generic user aliases used by the other Twitch events/macros.
        "userId": text(&payload["chatter_user_id"]),
        "userName": chatter_name,
        "userDisplayName": chatter_display_name,
        "broadcasterId": text(&payload["broadcaster_user_id"]),
        "broadcasterName": text(&payload["broadcaster_user_login"]),
        "broadcasterDisplayName": text(&payload["broadcaster_user_name"]),
        // Twurple: `color || null`
        "color": payload["color"].as_str().filter(|color| !color.is_empty()).map(Value::from).unwrap_or(Value::Null),
        "badges": badges(&payload["badges"]),
        "bits": payload["cheer"]["bits"].as_u64().unwrap_or(0),
        "isCheer": !payload["cheer"].is_null(),
        "isRedemption": payload["channel_points_custom_reward_id"].as_str().is_some_and(|id| !id.is_empty()),
        "rewardId": null_if_missing(&payload["channel_points_custom_reward_id"]),
        "parentMessageId": null_if_missing(&reply["parent_message_id"]),
        "parentMessageText": null_if_missing(&reply["parent_message_body"]),
        "parentMessageUserId": null_if_missing(&reply["parent_user_id"]),
        "parentMessageUserName": null_if_missing(&reply["parent_user_login"]),
        "parentMessageUserDisplayName": null_if_missing(&reply["parent_user_name"]),
        "threadMessageId": null_if_missing(&reply["thread_message_id"]),
        "threadMessageUserId": null_if_missing(&reply["thread_user_id"]),
        "threadMessageUserName": null_if_missing(&reply["thread_user_login"]),
        "threadMessageUserDisplayName": null_if_missing(&reply["thread_user_name"]),
        "sourceBroadcasterId": null_if_missing(&payload["source_broadcaster_user_id"]),
        "sourceBroadcasterName": null_if_missing(&payload["source_broadcaster_user_login"]),
        "sourceBroadcasterDisplayName": null_if_missing(&payload["source_broadcaster_user_name"]),
        "sourceMessageId": null_if_missing(&payload["source_message_id"]),
        "isSourceOnly": null_if_missing(&payload["is_source_only"]),
    })
}

pub(super) fn message(event: &'static Event, payload: Value, event_uuid: String) -> BoxFuture<'static, anyhow::Result<()>> {
    Box::pin(async move {
        let object = message_object(&payload);
        let text = object["messageText"].as_str().unwrap_or_default();
        // Commands are handled by the command system and must not also trigger the generic message event.
        if text.starts_with('!') { return Ok(()); }
        // Replies are handled as part of their conversation thread.
        if !object["parentMessageId"].is_null() { return Ok(()); }
        // Ignore messages from either of our own accounts (by id, so renames cannot matter).
        if super::super::client().is_some_and(|client| client.is_own_auth_user_id(object["chatterId"].as_str().unwrap_or_default())) { return Ok(()); }

        let chatter = [&object["chatterDisplayName"], &object["chatterName"], &object["chatterId"]].into_iter()
            .filter_map(Value::as_str).find(|name| !name.is_empty()).unwrap_or("unknown");
        log::regular(&format!("chat message from {chatter}: {text}"));
        // Keep the message -> event relation so a deleted chat message can cancel what it started.
        message_links::link_message_to_event(object["messageId"].as_str(), Some(&event_uuid));
        trigger_configured_event(event.config_name, macro_variables(object, &event_uuid), Some(interaction_name(event.config_name))).await;
        Ok(())
    })
}

pub(super) fn message_delete(event: &'static Event, payload: Value, event_uuid: String) -> BoxFuture<'static, anyhow::Result<()>> {
    Box::pin(async move {
        let mut object = Map::new();
        for (source, target) in [("message_id", "messageId"), ("target_user_id", "userId"), ("target_user_login", "userName"), ("target_user_name", "userDisplayName"),
            ("broadcaster_user_id", "broadcasterId"), ("broadcaster_user_login", "broadcasterName"), ("broadcaster_user_name", "broadcasterDisplayName")] {
            if let Some(value) = payload.get(source) { object.insert(target.to_owned(), value.clone()); }
        }
        let object = Value::Object(object);
        let message_id = object["messageId"].as_str().unwrap_or_default();
        let who = [&object["userDisplayName"], &object["userName"], &object["userId"]].into_iter().filter_map(Value::as_str).find(|name| !name.is_empty()).unwrap_or_default();
        log::regular(&format!("chat message deleted from {who}: {message_id}"));

        // A deleted chat message cancels what the original Message event started. Done before the
        // delete event is dispatched so that one is not queued behind work that should be gone.
        if let Some(linked) = message_links::event_uuid_by_message_id(message_id) {
            log::regular(&format!("message deleted, cancel linked interaction/event: {linked}"));
            interactions::cancel(&linked);
            macros::cancel_event(&linked);
            crate::overlay::alerts::remove_by_event_uuid(&linked);
            crate::tts::interrupt_by_event_uuid(&linked);
            super::release(&linked);
            message_links::unlink_message(message_id);
        }
        // Fired even when the deleted message was not linked to a Streambot message event.
        trigger_configured_event(event.config_name, macro_variables(object, &event_uuid), Some(interaction_name(event.config_name))).await;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload() -> Value {
        json!({
            "broadcaster_user_id": "1", "broadcaster_user_login": "streamer", "broadcaster_user_name": "Streamer",
            "chatter_user_id": "2", "chatter_user_login": "viewer", "chatter_user_name": "Viewer",
            "message_id": "m-1", "message": {"text": "hello Kappa", "fragments": [{"type": "text", "text": "hello "}, {"type": "emote", "text": "Kappa"}]},
            "message_type": "text", "color": "", "badges": [{"set_id": "subscriber", "id": "12", "info": "14"}, {"set_id": "vip", "id": "1", "info": ""}],
            "cheer": null, "reply": null, "channel_points_custom_reward_id": null,
        })
    }

    #[test]
    fn message_object_matches_twurple_defaults() {
        let object = message_object(&payload());
        assert_eq!((&object["messageId"], &object["messageText"], &object["messageType"]), (&json!("m-1"), &json!("hello Kappa"), &json!("text")));
        assert_eq!((&object["userId"], &object["userName"], &object["userDisplayName"]), (&json!("2"), &json!("viewer"), &json!("Viewer")));
        assert_eq!(object["badges"], json!({"subscriber": "12", "vip": "1"}));
        assert_eq!((&object["color"], &object["bits"], &object["isCheer"], &object["isRedemption"]), (&Value::Null, &json!(0), &json!(false), &json!(false)));
        assert_eq!((&object["parentMessageId"], &object["rewardId"], &object["sourceBroadcasterId"], &object["isSourceOnly"]), (&Value::Null, &Value::Null, &Value::Null, &Value::Null));
        assert_eq!(object["messageParts"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn replies_cheers_and_redemptions_are_flagged() {
        let mut data = payload();
        data["reply"] = json!({"parent_message_id": "p1", "parent_user_login": "other", "thread_message_id": "t1"});
        data["cheer"] = json!({"bits": 50});
        data["color"] = json!("#FF0000");
        data["channel_points_custom_reward_id"] = json!("reward");
        let object = message_object(&data);
        assert_eq!((&object["parentMessageId"], &object["parentMessageUserName"], &object["threadMessageId"]), (&json!("p1"), &json!("other"), &json!("t1")));
        assert_eq!((&object["bits"], &object["isCheer"], &object["isRedemption"], &object["rewardId"], &object["color"]),
            (&json!(50), &json!(true), &json!(true), &json!("reward"), &json!("#FF0000")));
    }

    #[tokio::test]
    async fn deleting_a_linked_message_unlinks_it() {
        let event = EVENTS.iter().find(|event| event.kind == "channel.chat.message_delete").unwrap();
        macros::store::insert("event_twitch_message_delete".to_owned(), json!({"name": "event_twitch_message_delete", "tasks": []}));
        message_links::link_message_to_event(Some("chat-del-1"), Some("Message_chat-del-1"));
        message_delete(event, json!({"message_id": "chat-del-1", "target_user_id": "2", "target_user_login": "viewer", "target_user_name": "Viewer",
            "broadcaster_user_id": "1", "broadcaster_user_login": "streamer", "broadcaster_user_name": "Streamer"}), "MessageDelete_x".into()).await.unwrap();
        assert_eq!(message_links::event_uuid_by_message_id("chat-del-1"), None);
    }

    #[test]
    fn chat_subscriptions_use_the_primary_user() {
        let subscriptions = subscriptions("1", "9", true);
        let message = subscriptions.iter().find(|s| s.kind == "channel.chat.message").unwrap();
        assert_eq!(message.condition, json!({"broadcaster_user_id": "1", "user_id": "1"}));
        assert!(subscriptions.iter().any(|s| s.kind == "channel.chat.message_delete"));
    }
}
