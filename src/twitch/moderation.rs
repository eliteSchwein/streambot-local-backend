//! Moderation and chat settings of the primary channel (TS `helper/TwitchModerationHelper.ts`) and the
//! panel APIs on top of it (`api/Twitch/*`).
//!
//! Like TS, every API answers `{error: true, message}` when something fails, and `{status: "okay", action, ...}`
//! otherwise. TS put the Twurple result object into `result`; it serialised to `{}`, here it is the
//! Helix `data[0]` (see PORTING.md).
use super::{commands::params::js_number, client, TwitchClient};
use crate::macros::template::to_js_string;
use anyhow::{bail, Result};
use reqwest::Method;
use serde_json::{json, Map, Value};
use std::sync::Arc;

/// JS `a ?? b`: only `null` (and a missing key) fall through.
fn nullish(value: Option<&Value>) -> Option<&Value> { value.filter(|value| !value.is_null()) }

/// `data?.a ?? data?.b ?? data?.c`
pub(crate) fn first<'a>(data: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|key| nullish(data.get(key)))
}

/// JS `Number(value)`, `None` for NaN.
pub(crate) fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Null => Some(0.0),
        Value::Bool(flag) => Some(f64::from(u8::from(*flag))),
        Value::Number(number) => number.as_f64(),
        Value::String(text) => js_number(text),
        _ => None,
    }
}

/// `Number(value ?? fallback)`.
fn number_or(value: Option<&Value>, fallback: f64) -> Option<f64> { value.map_or(Some(fallback), number) }

/// `String(value ?? "").trim()`
pub(crate) fn text(value: Option<&Value>) -> String {
    nullish(value).map(to_js_string).unwrap_or_default().trim().to_owned()
}

/// `String(value ?? "").trim() || undefined`
fn optional_text(value: Option<&Value>) -> Option<String> { Some(text(value)).filter(|text| !text.is_empty()) }

/// `data?.enabled !== false`: only a literal `false` switches off.
fn enabled(data: &Value) -> bool { data.get("enabled") != Some(&Value::Bool(false)) }

/// `Math.floor(Number(value))` when it is a finite number inside the range.
fn floored_in(value: Option<f64>, min: f64, max: f64) -> Option<i64> {
    let floored = value?.floor();
    (floored.is_finite() && floored >= min && floored <= max).then_some(floored as i64)
}

fn failure(error: &anyhow::Error) -> Value { json!({"error": true, "message": format!("{error:#}")}) }

/// Runs one action the way every TS API did: any failure becomes `{error: true, message}`.
async fn answer(fallback: &str, action: impl std::future::Future<Output = Result<Value>>) -> Value {
    match action.await {
        Ok(value) => value,
        Err(error) if error.to_string().is_empty() => json!({"error": true, "message": fallback}),
        Err(error) => failure(&error),
    }
}

/// The connected client and the primary channel it acts in (TS `getContext`).
pub(crate) struct Context { pub client: Arc<TwitchClient>, pub channel: String }

pub(crate) fn context() -> Result<Context> {
    let Some(client) = client() else { bail!("twitch is not connected") };
    let Some(channel) = client.primary_channel_id().map(str::to_owned) else { bail!("twitch is not connected") };
    Ok(Context { client, channel })
}

impl Context {
    /// Moderation endpoints: the broadcaster acts as the moderator.
    fn moderated(&self) -> [(&str, &str); 2] { [("broadcaster_id", &self.channel), ("moderator_id", &self.channel)] }

    async fn call(&self, method: Method, path: &str, query: &[(&str, &str)], body: Option<Value>) -> Result<Value> {
        self.client.helix(method, path, query, body).await
    }

    /// TS `resolveTwitchUser`: an object (`id`, `name`, `login`), a numeric id or a login.
    pub(crate) async fn resolve_user(&self, value: &Value) -> Result<Option<Value>> {
        if let Value::Object(object) = value {
            if let Some(id) = object.get("id").filter(|id| super::commands::params::js_truthy(id)) {
                return self.client.user_by_id(&to_js_string(id)).await;
            }
            if let Some(name) = ["name", "login"].iter().find_map(|key| object.get(*key).filter(|name| super::commands::params::js_truthy(name))) {
                return self.client.user_by_login(to_js_string(name).trim().trim_start_matches('@').trim()).await;
            }
        }
        let input = if value.is_null() { String::new() } else { to_js_string(value) };
        let input = input.trim();
        let input = input.strip_prefix('@').unwrap_or(input);
        if input.is_empty() { return Ok(None); }
        if input.bytes().all(|byte| byte.is_ascii_digit()) { self.client.user_by_id(input).await } else { self.client.user_by_login(input).await }
    }

    pub(crate) async fn require_user(&self, value: &Value) -> Result<Value> {
        match self.resolve_user(value).await? { Some(user) => Ok(user), None => bail!("twitch user not found") }
    }

    /// Ban, or timeout when there is a duration. Answers the Helix ban entry.
    pub(crate) async fn ban(&self, user_id: &str, duration: Option<i64>, reason: Option<&str>) -> Result<Value> {
        let mut data = Map::from_iter([("user_id".to_owned(), json!(user_id))]);
        if let Some(duration) = duration { data.insert("duration".into(), json!(duration)); }
        if let Some(reason) = reason { data.insert("reason".into(), json!(reason)); }
        Ok(self.call(Method::POST, "moderation/bans", &self.moderated(), Some(json!({"data": data}))).await?["data"][0].clone())
    }

    /// Updates chat settings; `settings` holds the snake_case Helix fields. Answers the new settings.
    pub(crate) async fn chat_settings(&self, settings: Map<String, Value>) -> Result<Value> {
        Ok(self.call(Method::PATCH, "chat/settings", &self.moderated(), Some(Value::Object(settings))).await?["data"][0].clone())
    }

    async fn delete_chat_messages(&self, message_id: Option<&str>) -> Result<()> {
        let mut query = self.moderated().to_vec();
        if let Some(id) = message_id { query.push(("message_id", id)); }
        self.call(Method::DELETE, "moderation/chat", &query, None).await.map(|_| ())
    }

    pub(crate) async fn clear_chat(&self) -> Result<()> { self.delete_chat_messages(None).await }

    pub(crate) async fn set_moderator(&self, user_id: &str, add: bool) -> Result<()> {
        let query = [("broadcaster_id", self.channel.as_str()), ("user_id", user_id)];
        self.call(if add { Method::POST } else { Method::DELETE }, "moderation/moderators", &query, None).await.map(|_| ())
    }

    pub(crate) async fn set_vip(&self, user_id: &str, add: bool) -> Result<()> {
        let query = [("broadcaster_id", self.channel.as_str()), ("user_id", user_id)];
        self.call(if add { Method::POST } else { Method::DELETE }, "channels/vips", &query, None).await.map(|_| ())
    }
}

fn user_summary(user: &Value) -> Value {
    json!({"id": user["id"], "login": user["login"], "display_name": user["display_name"]})
}

/// Timeout duration of the API: seconds, 1 to two weeks.
fn timeout_seconds(duration: Option<f64>) -> Result<i64> {
    match floored_in(duration, 1.0, 1_209_600.0) {
        Some(seconds) => Ok(seconds),
        None => bail!("timeout duration must be between 1 and 1209600 seconds"),
    }
}

fn slow_settings(enabled: bool, delay: Option<f64>) -> Result<(Map<String, Value>, Option<i64>)> {
    if !enabled { return Ok((Map::from_iter([("slow_mode".into(), json!(false))]), None)); }
    let Some(seconds) = floored_in(delay, 3.0, 120.0) else { bail!("slow chat delay must be between 3 and 120 seconds") };
    Ok((Map::from_iter([("slow_mode".into(), json!(true)), ("slow_mode_wait_time".into(), json!(seconds))]), Some(seconds)))
}

fn followers_settings(enabled: bool, delay: Option<f64>) -> Result<(Map<String, Value>, Option<i64>)> {
    if !enabled { return Ok((Map::from_iter([("follower_mode".into(), json!(false))]), None)); }
    let Some(minutes) = floored_in(delay, 0.0, 129_600.0) else { bail!("followers-only delay must be between 0 and 129600 minutes") };
    Ok((Map::from_iter([("follower_mode".into(), json!(true)), ("follower_mode_duration".into(), json!(minutes))]), Some(minutes)))
}

/// UTF-16 length like JS `string.length`.
fn js_length(text: &str) -> usize { text.encode_utf16().count() }

async fn timeout(data: &Value) -> Result<Value> {
    let context = context()?;
    let user = context.require_user(first(data, &["user", "id", "login"]).unwrap_or(&Value::Null)).await?;
    let seconds = timeout_seconds(number_or(data.get("duration").filter(|value| !value.is_null()), 60.0))?;
    let reason = optional_text(data.get("reason"));
    let result = context.ban(user["id"].as_str().unwrap_or_default(), Some(seconds), reason.as_deref()).await?;
    Ok(json!({"status": "okay", "action": "timeout", "user": user_summary(&user), "duration": seconds, "reason": reason, "result": result}))
}

async fn ban(data: &Value) -> Result<Value> {
    let context = context()?;
    let user = context.require_user(first(data, &["user", "id", "login"]).unwrap_or(&Value::Null)).await?;
    let reason = optional_text(data.get("reason"));
    let result = context.ban(user["id"].as_str().unwrap_or_default(), None, reason.as_deref()).await?;
    Ok(json!({"status": "okay", "action": "ban", "user": user_summary(&user), "reason": reason, "result": result}))
}

async fn unban(data: &Value) -> Result<Value> {
    let context = context()?;
    let user = context.require_user(first(data, &["user", "id", "login"]).unwrap_or(&Value::Null)).await?;
    let mut query = context.moderated().to_vec();
    query.push(("user_id", user["id"].as_str().unwrap_or_default()));
    context.call(Method::DELETE, "moderation/bans", &query, None).await?;
    Ok(json!({"status": "okay", "action": "unban", "user": user_summary(&user)}))
}

async fn warn(data: &Value) -> Result<Value> {
    let context = context()?;
    let user = context.require_user(first(data, &["user", "id", "login"]).unwrap_or(&Value::Null)).await?;
    let reason = text(data.get("reason"));
    if reason.is_empty() { bail!("warning reason is required"); }
    if js_length(&reason) > 500 { bail!("warning reason must not exceed 500 characters"); }
    let body = json!({"data": {"user_id": user["id"], "reason": reason}});
    let result = context.call(Method::POST, "moderation/warnings", &context.moderated(), Some(body)).await?["data"][0].clone();
    Ok(json!({"status": "okay", "action": "warn", "user": user_summary(&user), "reason": reason, "result": result}))
}

async fn clear_chat() -> Result<Value> {
    context()?.clear_chat().await?;
    Ok(json!({"status": "okay", "action": "clear_chat"}))
}

async fn delete_message(data: &Value) -> Result<Value> {
    let context = context()?;
    let id = text(first(data, &["message_id", "messageId", "id"]));
    if id.is_empty() { bail!("message_id is required"); }
    context.delete_chat_messages(Some(&id)).await?;
    Ok(json!({"status": "okay", "action": "delete_message", "message_id": id}))
}

async fn slow_chat(data: &Value) -> Result<Value> {
    let context = context()?;
    let enabled = enabled(data);
    let (settings, delay) = slow_settings(enabled, number_or(first(data, &["delay", "duration"]), 30.0))?;
    let result = context.chat_settings(settings).await?;
    let mut answer = json!({"status": "okay", "action": "slow_chat", "enabled": enabled, "result": result});
    if let Some(delay) = delay { answer["delay"] = json!(delay); }
    Ok(answer)
}

async fn followers_only(data: &Value) -> Result<Value> {
    let context = context()?;
    let enabled = enabled(data);
    let (settings, delay) = followers_settings(enabled, number_or(first(data, &["delay", "duration"]), 0.0))?;
    let result = context.chat_settings(settings).await?;
    Ok(json!({"status": "okay", "action": "followers_only", "enabled": enabled, "delay": delay, "result": result}))
}

/// Emote only, subscribers only and unique chat: one boolean setting.
async fn chat_mode(data: &Value, field: &str, action: &str) -> Result<Value> {
    let context = context()?;
    let enabled = enabled(data);
    let result = context.chat_settings(Map::from_iter([(field.to_owned(), json!(enabled))])).await?;
    Ok(json!({"status": "okay", "action": action, "enabled": enabled, "result": result}))
}

/// Moderator and VIP: `action` other than `remove` (any case) adds.
async fn membership(data: &Value, moderator: bool) -> Result<Value> {
    let context = context()?;
    let action = nullish(data.get("action")).map_or_else(|| "add".to_owned(), |action| to_js_string(action).to_lowercase());
    let add = action != "remove";
    let user = context.require_user(first(data, &["user", "id", "login"]).unwrap_or(&Value::Null)).await?;
    let id = user["id"].as_str().unwrap_or_default();
    if moderator { context.set_moderator(id, add).await? } else { context.set_vip(id, add).await? }
    let kind = if moderator { "moderator" } else { "vip" };
    Ok(json!({"status": "okay", "action": format!("{}_{kind}", if add { "add" } else { "remove" }), "enabled": add, "user": user_summary(&user)}))
}

async fn shield_mode(data: &Value) -> Result<Value> {
    let context = context()?;
    let enabled = enabled(data);
    let result = context.call(Method::PUT, "moderation/shield_mode", &context.moderated(), Some(json!({"is_active": enabled}))).await?["data"][0].clone();
    Ok(json!({"status": "okay", "action": "shield_mode", "enabled": enabled, "result": result}))
}

/// `UserInfoApi`: errors carry the text in `error` too, clients show that.
async fn user_info(data: &Value) -> Value {
    let user = text(first(data, &["user", "login", "id"]));
    let failure = |message: &str| json!({"error": message, "message": message});
    if user.is_empty() { return failure("missing user"); }
    let Some(client) = client() else { return failure("twitch is not connected") };
    match super::users::get_user_info(&client, &user).await {
        Ok(Some(info)) => info,
        Ok(None) => failure("user not found"),
        Err(error) => failure(&format!("{error:#}")),
    }
}

pub fn register_apis() -> Result<(), String> {
    use crate::{abstracts::api::FnApi, server::apis::register};
    register(FnApi::post("twitch/moderation/ban", "twitch_ban", |data| async move { answer("ban failed", ban(&data)).await }))?;
    register(FnApi::post("twitch/moderation/timeout", "twitch_timeout", |data| async move { answer("timeout failed", timeout(&data)).await }))?;
    register(FnApi::post("twitch/moderation/unban", "twitch_unban", |data| async move { answer("unban failed", unban(&data)).await }))?;
    register(FnApi::post("twitch/moderation/warn", "twitch_warn", |data| async move { answer("warn failed", warn(&data)).await }))?;
    register(FnApi::post("twitch/moderation/clear-chat", "twitch_clear_chat", |_| async move { answer("clear chat failed", clear_chat()).await }))?;
    register(FnApi::post("twitch/moderation/delete-message", "twitch_delete_message", |data| async move { answer("delete message failed", delete_message(&data)).await }))?;
    register(FnApi::post("twitch/moderation/moderator", "twitch_moderator", |data| async move { answer("moderator update failed", membership(&data, true)).await }))?;
    register(FnApi::post("twitch/moderation/vip", "twitch_vip", |data| async move { answer("VIP update failed", membership(&data, false)).await }))?;
    register(FnApi::post("twitch/moderation/shield-mode", "twitch_shield_mode", |data| async move { answer("shield-mode update failed", shield_mode(&data)).await }))?;
    register(FnApi::post("twitch/chat/slow", "twitch_slow_chat", |data| async move { answer("slow chat update failed", slow_chat(&data)).await }))?;
    register(FnApi::post("twitch/chat/followers-only", "twitch_followers_only", |data| async move { answer("followers-only update failed", followers_only(&data)).await }))?;
    register(FnApi::post("twitch/chat/emote-only", "twitch_emote_only", |data| async move { answer("emote-only update failed", chat_mode(&data, "emote_mode", "emote_only")).await }))?;
    register(FnApi::post("twitch/chat/subscribers-only", "twitch_subscribers_only", |data| async move { answer("subscribers-only update failed", chat_mode(&data, "subscriber_mode", "subscribers_only")).await }))?;
    register(FnApi::post("twitch/chat/unique", "twitch_unique_chat", |data| async move { answer("unique chat update failed", chat_mode(&data, "unique_chat_mode", "unique_chat")).await }))?;
    register(FnApi::post("twitch/user", "twitch_user_info", |data| async move { user_info(&data).await }))?;
    register(FnApi::get("twitch/eventsub/status", "twitch_eventsub_status", |_| async move { super::eventsub::status(client().as_deref()) }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coercions_follow_javascript() {
        let data = json!({"a": null, "b": "45", "c": true, "d": "x", "e": " 7 ", "f": ""});
        assert_eq!(first(&data, &["a", "b"]), Some(&json!("45")), "null falls through like ??");
        assert_eq!(first(&data, &["zz"]), None);
        assert_eq!((number(&data["a"]), number(&data["b"]), number(&data["c"]), number(&data["d"]), number(&data["e"]), number(&data["f"])), (Some(0.0), Some(45.0), Some(1.0), None, Some(7.0), Some(0.0)));
        assert_eq!((number_or(None, 60.0), number_or(Some(&json!("x")), 60.0), number_or(Some(&json!(5)), 60.0)), (Some(60.0), None, Some(5.0)));
        assert_eq!((text(data.get("a")), text(data.get("e")), text(data.get("zz"))), (String::new(), "7".into(), String::new()));
        assert_eq!((optional_text(data.get("f")), optional_text(data.get("e"))), (None, Some("7".into())));
    }

    #[test]
    fn only_a_literal_false_disables() {
        assert!(enabled(&json!({})) && enabled(&json!(null)) && enabled(&json!({"enabled": "false"})) && enabled(&json!({"enabled": 0})) && enabled(&json!({"enabled": null})));
        assert!(!enabled(&json!({"enabled": false})));
    }

    #[test]
    fn timeouts_and_delays_are_floored_and_ranged() {
        assert_eq!(timeout_seconds(Some(60.9)).unwrap(), 60);
        assert!(timeout_seconds(Some(0.5)).is_err() && timeout_seconds(Some(1_209_601.0)).is_err() && timeout_seconds(None).is_err() && timeout_seconds(Some(f64::INFINITY)).is_err());
        assert_eq!(timeout_seconds(Some(1_209_600.0)).unwrap(), 1_209_600);

        let (settings, delay) = slow_settings(true, Some(30.0)).unwrap();
        assert_eq!((Value::Object(settings), delay), (json!({"slow_mode": true, "slow_mode_wait_time": 30}), Some(30)));
        assert_eq!(slow_settings(false, None).unwrap(), (Map::from_iter([("slow_mode".to_owned(), json!(false))]), None), "a disabled mode does not check the delay");
        assert!(slow_settings(true, Some(2.0)).is_err() && slow_settings(true, Some(121.0)).is_err());

        let (settings, delay) = followers_settings(true, Some(0.0)).unwrap();
        assert_eq!((Value::Object(settings), delay), (json!({"follower_mode": true, "follower_mode_duration": 0}), Some(0)));
        assert!(followers_settings(true, Some(-1.0)).is_err() && followers_settings(true, Some(129_601.0)).is_err());
        assert!(followers_settings(false, Some(-1.0)).is_ok());
    }

    #[test]
    fn warn_length_counts_utf16_units() {
        assert_eq!(js_length("a😀"), 3);
    }

    #[test]
    fn failures_have_the_ts_shape() {
        assert_eq!(failure(&anyhow::anyhow!("boom")), json!({"error": true, "message": "boom"}));
    }

    #[tokio::test]
    async fn everything_fails_politely_while_disconnected() {
        let data = json!({"user": "someone"});
        for answer in [super::answer("ban failed", ban(&data)).await, super::answer("clear chat failed", clear_chat()).await, super::answer("shield-mode update failed", shield_mode(&data)).await] {
            assert_eq!(answer, json!({"error": true, "message": "twitch is not connected"}));
        }
        assert_eq!(user_info(&json!({})).await, json!({"error": "missing user", "message": "missing user"}));
        assert_eq!(super::super::eventsub::status(None)["listener_active"], false);
    }
}
