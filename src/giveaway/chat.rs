//! GiveawayEnterCommand, including the configurable Twitch eligibility rules.
use super::{STATE, User, emit, now_ms};
use crate::{
    config::settings,
    internal::log,
    locale::translate,
    twitch::{
        self, access,
        commands::{Command, Context, config::reply_access_error, state},
    },
};
use serde_json::{Value, json};
use std::sync::Arc;

pub fn command() -> Command {
    let settings = settings::section("giveaway");
    let name = settings["giveawayCommand"]
        .as_str()
        .unwrap_or("ticket")
        .to_owned();
    let registered_name = name.clone();
    Command::new(
        &name,
        vec![],
        0.0,
        0.0,
        Arc::new(move |_, context| Box::pin(enter(registered_name.clone(), context))),
    )
}

async fn reply_error(context: &Context, key: &str) {
    if state::show_error_message() {
        context.reply(&translate(key, &[])).await;
    }
}

async fn enter(registered_name: String, context: Context) {
    let settings = settings::section("giveaway");
    if settings["giveawayCommand"] != registered_name {
        return;
    }
    let (round, status) = {
        let state = STATE.lock().await;
        (
            state.round,
            state.entry_status(&context.user_id, state.round, now_ms()),
        )
    };
    if let Err(key) = status {
        reply_error(&context, key).await;
        return;
    }
    let Some(client) = twitch::client() else {
        return;
    };
    let user = match client.user_by_id(&context.user_id).await {
        Ok(Some(user)) => user,
        Ok(None) => return,
        Err(error) => {
            log::warn(&format!("giveaway user lookup failed: {error:#}"));
            return;
        }
    };
    let Some(user) = User::from_value(&user) else {
        return;
    };
    let access = access::check(
        Some(&client),
        access::Check {
            user_id: &context.user_id,
            user_name: &context.user_name,
            channel_name: &context.broadcaster_name,
            broadcaster_id: client
                .primary_channel_id()
                .unwrap_or(&context.broadcaster_id),
            badge_info: Some(&context.badge_info),
            requirements: &settings,
        },
    )
    .await;
    if !access.allowed {
        reply_access_error(&context, &access).await;
        return;
    }

    let entry = add_user(user, round, &settings).await;
    match entry {
        Ok(()) => {
            context.reply(&translate("giveaway.registered", &[])).await;
        }
        Err(key) => reply_error(&context, key).await,
    }
}

async fn add_user(user: User, round: uuid::Uuid, settings: &Value) -> Result<(), &'static str> {
    let mut state = STATE.lock().await;
    state.entry_status(&user.id, round, now_ms())?;
    let event = json!({
        "userId": user.id, "userName": user.name, "userDisplayName": user.display_name, "giveawayText": state.giveaway_text,
        "totalEntries": state.users.len() + 1, "giveawayCommand": settings["giveawayCommand"],
    });
    let extra = json!({"user": user});
    state.users.push(user);
    state.notify();
    state.persist().await;
    emit("event_giveaway_register", &state, settings, event, extra);
    Ok(())
}
