use super::auth::{AuthKind, TwitchAuth};
use anyhow::{Context, Result, bail};
use reqwest::{Client as HttpClient, Method};
use serde_json::{Value, json};
use std::sync::{Mutex, OnceLock};

/// Which of the two Twitch accounts a request is made with.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Account { Message, Control }

impl Account {
    /// TS `normalizeOutgoingAccount`: `streamer` is an old alias of `control`; anything else is `message`.
    pub fn normalize(account: Option<&str>) -> Self {
        match account.map(|a| a.trim().to_lowercase()).as_deref() { Some("streamer" | "control") => Self::Control, _ => Self::Message }
    }
    fn name(self) -> &'static str { match self { Self::Message => "message", Self::Control => "control" } }
}

/// A Helix request that depends on who sends it.
struct Outgoing { method: Method, path: String, query: Vec<(String, String)>, body: Option<Value> }

impl Outgoing {
    fn post(path: &str, query: &[(&str, &str)], body: Value) -> Self {
        Self { method: Method::POST, path: path.to_owned(), query: query.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect(), body: Some(body) }
    }
}

pub struct TwitchClient {
    http: HttpClient,
    auth: TwitchAuth,
    /// Access tokens change when they are refreshed; read them through `token()`.
    control_token: Mutex<String>,
    message_token: Mutex<Option<String>>,
    /// User id of the control token (the moderator for follower/moderation subscriptions).
    pub control_user_id: String,
    message_user_id: Mutex<Option<String>>,
    /// Helix user of the control account's channel (TS `getPrimaryChannel()`).
    primary: OnceLock<Value>,
    pub channels: Vec<String>,
}
impl TwitchClient {
    pub async fn connect(config: &crate::config::TwitchConfig, cloud: &crate::config::CloudConfig) -> Result<Option<Self>> {
        let mut auth = TwitchAuth::new(config, cloud);
        auth.load().await?;
        let Some(control) = auth.usable_token(AuthKind::Control).await? else {
            crate::internal::log::warn("Twitch control auth is missing; skipping Twitch initialization");
            return Ok(None);
        };
        auth.require_client_id()?;
        let http = HttpClient::builder().timeout(std::time::Duration::from_secs(15)).build()?;
        let mut instance = Self {
            http, auth, control_token: Mutex::new(control.access_token),
            message_token: Mutex::new(None), control_user_id: String::new(), message_user_id: Mutex::new(None), primary: OnceLock::new(), channels: Vec::new(),
        };
        let validated = instance.validate_token(&instance.token(false)).await.context("Twitch control auth validation failed")?;
        instance.control_user_id = validated["user_id"].as_str().unwrap_or_default().to_owned();
        // The channel is the control account itself; there is no channel setting.
        instance.channels = validated["login"].as_str().map(str::to_owned).into_iter().collect();
        crate::internal::log::success("Twitch control auth validated");
        if let Some(message) = instance.auth.usable_token(AuthKind::Message).await? {
            match instance.validate_token(&message.access_token).await {
                Ok(validated) => {
                    *instance.message_user_id.lock().unwrap() = validated["user_id"].as_str().map(str::to_owned);
                    *instance.message_token.lock().unwrap() = Some(message.access_token);
                    crate::internal::log::success("Twitch message auth validated");
                }
                Err(e) => crate::internal::log::warn(&format!("Twitch message auth unavailable; using control auth: {e}")),
            }
        }
        match instance.channels.first() {
            Some(channel) => match instance.user_by_login(channel).await {
                Ok(Some(user)) => { let _ = instance.primary.set(user); }
                Ok(None) => crate::internal::log::warn(&format!("Twitch channel {channel} not found")),
                Err(error) => crate::internal::log::warn(&format!("could not load Twitch channel {channel}: {error:#}")),
            },
            None => crate::internal::log::warn("Twitch control auth has no login; cannot determine the channel"),
        }
        // TODO: Chat listener and command registration (TwitchCommands.ts).
        // TODO: EventSub WebSocket and subscription/event registrations (Client.ts).
        // TODO: Reconnect generation, retry/backoff, permission refresh and event lifecycle.
        Ok(Some(instance))
    }
    pub async fn validate_token(&self, token: &str) -> Result<Value> {
        let response = self.http.get("https://id.twitch.tv/oauth2/validate")
            .header("Authorization", format!("OAuth {token}"))
            .send().await?;
        let code = response.status();
        let payload: Value = response.json().await?;
        if !code.is_success() { bail!("Twitch token validation HTTP {code}: {}", payload.get("message").and_then(Value::as_str).unwrap_or("invalid token")); }
        if let Some(actual_id) = payload.get("client_id").and_then(Value::as_str) {
            if actual_id != self.auth.client_id { bail!("Twitch token belongs to a different client ID") }
        }
        Ok(payload)
    }
    /// The access token for control auth, or message auth (falling back to control auth when
    /// there is none).
    fn token(&self, message_auth: bool) -> String {
        if message_auth {
            if let Some(token) = self.message_token.lock().unwrap().clone() { return token; }
        }
        self.control_token.lock().unwrap().clone()
    }

    /// After a 401: refresh the token that was used (TS `RefreshingAuthProvider`). Returns whether
    /// a new token is available. Tokens are renewed by the cloud.
    async fn refresh_token(&self, message_auth: bool) -> bool {
        let kind = if message_auth && self.message_token.lock().unwrap().is_some() { AuthKind::Message } else { AuthKind::Control };
        if !self.auth.can_refresh() { return false; }
        let refreshed = match self.auth.token(kind).await {
            Ok(Some(stored)) => self.auth.refresh(kind, &stored).await,
            Ok(None) => return false,
            Err(error) => Err(error),
        };
        match refreshed {
            Ok(token) => {
                match kind {
                    AuthKind::Control => *self.control_token.lock().unwrap() = token.access_token,
                    AuthKind::Message => *self.message_token.lock().unwrap() = Some(token.access_token),
                }
                true
            }
            Err(error) => { crate::internal::log::warn(&format!("Twitch token refresh failed: {error:#}")); false }
        }
    }

    async fn api(&self, method: Method, path: &str, query: &[(&str, &str)], body: Option<Value>, message_auth: bool) -> Result<Value> {
        let mut retried = false;
        loop {
            let mut request = self.http.request(method.clone(), format!("https://api.twitch.tv/helix/{path}"))
                .header("Client-Id", &self.auth.client_id)
                .bearer_auth(self.token(message_auth)).query(query);
            if let Some(body) = &body { request = request.json(body); }
            let response = request.send().await?;
            let status = response.status();
            if status == reqwest::StatusCode::UNAUTHORIZED && !retried && self.refresh_token(message_auth).await {
                retried = true;
                continue;
            }
            let text = response.text().await?;
            let payload: Value = if text.is_empty() { Value::Null } else { serde_json::from_str(&text).with_context(|| format!("invalid Twitch Helix response: {text}"))? };
            if !status.is_success() { bail!("Twitch Helix HTTP {status}: {}", payload.get("message").and_then(Value::as_str).unwrap_or(&text)); }
            return Ok(payload);
        }
    }
    /// A Helix call with the control account's token (moderation, chat settings, polls, ...).
    /// Answers the parsed body, `Null` for an empty one.
    pub async fn helix(&self, method: Method, path: &str, query: &[(&str, &str)], body: Option<Value>) -> Result<Value> {
        self.api(method, path, query, body, false).await
    }
    /// Creates an EventSub subscription on a WebSocket session. A 409 means it already
    /// exists for this session, which is fine.
    pub async fn create_eventsub_subscription(&self, subscription: &super::eventsub::Subscription, session_id: &str) -> Result<()> {
        let body = json!({
            "type": subscription.kind, "version": subscription.version, "condition": subscription.condition,
            "transport": {"method": "websocket", "session_id": session_id},
        });
        match self.api(Method::POST, "eventsub/subscriptions", &[], Some(body), false).await {
            Err(error) if error.to_string().contains("HTTP 409") => Ok(()),
            other => other.map(|_| ()),
        }
    }
    /// The Helix user of the primary channel: `id`, `login`, `display_name`, `broadcaster_type`, ...
    pub fn primary_channel(&self) -> Option<&Value> { self.primary.get() }
    pub fn primary_channel_id(&self) -> Option<&str> { self.primary_channel()?["id"].as_str() }
    pub fn primary_channel_name(&self) -> Option<&str> { self.primary_channel()?["login"].as_str() }

    /// Follows Helix pagination (`first=100`, `after` cursor) and collects every `data` entry.
    pub async fn get_all(&self, path: &str, query: &[(&str, &str)]) -> Result<Vec<Value>> {
        let mut items = Vec::new();
        let mut cursor = String::new();
        loop {
            let mut page_query = query.to_vec();
            page_query.push(("first", "100"));
            if !cursor.is_empty() { page_query.push(("after", &cursor)); }
            let page = self.api(Method::GET, path, &page_query, None, false).await?;
            items.extend(page["data"].as_array().cloned().unwrap_or_default());
            match page["pagination"]["cursor"].as_str().filter(|next| !next.is_empty()) {
                Some(next) => cursor = next.to_owned(),
                None => return Ok(items),
            }
        }
    }
    /// Moderators of a channel (`user_id`, `user_login`, `user_name`).
    pub async fn moderators(&self, broadcaster_id: &str) -> Result<Vec<Value>> {
        self.get_all("moderation/moderators", &[("broadcaster_id", broadcaster_id)]).await
    }
    /// VIPs of a channel (`user_id`, `user_login`, `user_name`).
    pub async fn vips(&self, broadcaster_id: &str) -> Result<Vec<Value>> {
        self.get_all("channels/vips", &[("broadcaster_id", broadcaster_id)]).await
    }
    pub async fn user_by_login(&self, login: &str) -> Result<Option<Value>> {
        let value = self.api(Method::GET, "users", &[("login", login)], None, false).await?;
        Ok(value["data"].as_array().and_then(|a| a.first()).cloned())
    }
    pub async fn user_by_id(&self, id: &str) -> Result<Option<Value>> {
        let value = self.api(Method::GET, "users", &[("id", id)], None, false).await?;
        Ok(value["data"].as_array().and_then(|a| a.first()).cloned())
    }
    pub async fn stream_by_user_id(&self, id: &str) -> Result<Option<Value>> {
        let value = self.api(Method::GET, "streams", &[("user_id", id)], None, false).await?;
        Ok(value["data"].as_array().and_then(|a| a.first()).cloned())
    }
    /// Helix follow entry of a user in a channel (`followed_at`), `None` when not following.
    pub async fn channel_follower(&self, broadcaster_id: &str, user_id: &str) -> Result<Option<Value>> {
        let value = self.api(Method::GET, "channels/followers", &[("broadcaster_id", broadcaster_id), ("user_id", user_id)], None, false).await?;
        Ok(value["data"].as_array().and_then(|a| a.first()).cloned())
    }
    /// Helix subscription of a user (`tier`, `is_gift`, `gifter_id`, `gifter_login`, `gifter_name`);
    /// `None` when not subscribed (Twitch answers 404, which is an error here).
    pub async fn subscriber(&self, broadcaster_id: &str, user_id: &str) -> Result<Option<Value>> {
        let value = self.api(Method::GET, "subscriptions", &[("broadcaster_id", broadcaster_id), ("user_id", user_id)], None, false).await?;
        Ok(value["data"].as_array().and_then(|a| a.first()).cloned())
    }
    pub async fn is_moderator(&self, broadcaster_id: &str, user_id: &str) -> Result<bool> {
        let value = self.api(Method::GET, "moderation/moderators", &[("broadcaster_id", broadcaster_id), ("user_id", user_id)], None, false).await?;
        Ok(value["data"].as_array().is_some_and(|a| !a.is_empty()))
    }
    pub async fn is_vip(&self, broadcaster_id: &str, user_id: &str) -> Result<bool> {
        let value = self.api(Method::GET, "channels/vips", &[("broadcaster_id", broadcaster_id), ("user_id", user_id)], None, false).await?;
        Ok(value["data"].as_array().is_some_and(|a| !a.is_empty()))
    }
    /// Turns Shield Mode on or off in the primary channel (the broadcaster acts as the moderator).
    pub async fn update_shield_mode(&self, active: bool) -> Result<()> {
        let id = self.primary_channel_id().context("primary channel is not known")?;
        self.api(Method::PUT, "moderation/shield_mode", &[("broadcaster_id", id), ("moderator_id", id)], Some(json!({"is_active": active})), false).await.map(|_| ())
    }
    pub async fn game_by_name(&self, name: &str) -> Result<Option<Value>> {
        let value = self.api(Method::GET, "games", &[("name", name)], None, false).await?;
        Ok(value["data"].as_array().and_then(|a| a.first()).cloned())
    }
    /// Sets the category of the primary channel (TS `updateChannelInfo(primaryChannel, {gameId})`).
    pub async fn update_channel_game(&self, game_id: &str) -> Result<()> {
        let id = self.primary_channel_id().context("primary channel is not known")?;
        self.api(Method::PATCH, "channels", &[("broadcaster_id", id)], Some(json!({"game_id": game_id})), false).await.map(|_| ())
    }
    pub async fn game_by_id(&self, id: &str) -> Result<Option<Value>> {
        let value = self.api(Method::GET, "games", &[("id", id)], None, false).await?;
        Ok(value["data"].as_array().and_then(|a| a.first()).cloned())
    }
    /// TS `isOwnAuthUserId`: messages from either of our own accounts.
    pub fn is_own_auth_user_id(&self, user_id: &str) -> bool {
        let id = user_id.trim();
        !id.is_empty() && (id == self.control_user_id || self.message_user_id.lock().unwrap().as_deref() == Some(id))
    }

    /// Accounts to try for an outgoing message, with the id of the user each one sends as
    /// (TS `getOutgoingBots`): the message account first when it exists and is preferred.
    fn outgoing_accounts(&self, preferred: Account) -> Vec<(Account, String)> {
        let mut accounts = Vec::new();
        if preferred == Account::Message {
            if let Some(id) = self.message_user_id.lock().unwrap().clone().filter(|_| self.message_token.lock().unwrap().is_some()) {
                accounts.push((Account::Message, id));
            }
        }
        accounts.push((Account::Control, self.control_user_id.clone()));
        accounts
    }

    /// TS `withMessageFallback`: runs a request as the message account and, if that fails, as the
    /// control account. `request` builds it from the id of the user sending. Failures are logged
    /// and reported as `false`, never raised: chat feedback must not break the caller.
    async fn with_message_fallback(&self, action: &str, account: Option<&str>, request: impl Fn(&str) -> Outgoing) -> bool {
        let preferred = Account::normalize(account);
        let mut last_error = None;
        for (account, sender_id) in self.outgoing_accounts(preferred) {
            if sender_id.is_empty() {
                last_error = Some(anyhow::anyhow!("missing {} auth user id", account.name()));
                continue;
            }
            let Outgoing { method, path, query, body } = request(&sender_id);
            let query: Vec<(&str, &str)> = query.iter().map(|(key, value)| (key.as_str(), value.as_str())).collect();
            match self.api(method, &path, &query, body, account == Account::Message).await {
                Ok(_) => {
                    if account == Account::Message { crate::internal::log::regular(&format!("twitch {action} sent via message auth")); }
                    return true;
                }
                Err(error) if account == Account::Message => {
                    crate::internal::log::warn(&format!("twitch {action} via message auth failed - fallback to control auth: {error:#}"));
                    last_error = Some(error);
                }
                Err(error) => {
                    crate::internal::log::warn(&format!("twitch {action} failed: {error:#}"));
                    last_error = Some(error);
                }
            }
        }
        if last_error.is_some() { crate::internal::log::warn(&format!("twitch {action} failed on all auth providers")); }
        false
    }

    fn broadcaster_or_primary(&self, channel_id: Option<&str>, action: &str) -> Option<String> {
        let id = channel_id.map(str::trim).filter(|id| !id.is_empty()).or_else(|| self.primary_channel_id())?.to_owned();
        if id.is_empty() { crate::internal::log::warn(&format!("twitch {action} skipped: primary broadcaster id is missing")); return None; }
        Some(id)
    }

    /// TS `sendMessage`.
    pub async fn send_message(&self, message: &str, channel_id: Option<&str>, account: Option<&str>) -> bool {
        let Some(broadcaster_id) = self.broadcaster_or_primary(channel_id, "send message") else { return false };
        self.with_message_fallback("send message", account, |sender_id| Outgoing::post("chat/messages", &[],
            json!({"broadcaster_id": broadcaster_id, "sender_id": sender_id, "message": message}))).await
    }

    /// TS `reply`: a reply to the chat message `reply_parent_message_id`.
    pub async fn reply(&self, message: &str, reply_parent_message_id: &str, channel_id: Option<&str>) -> bool {
        let Some(broadcaster_id) = self.broadcaster_or_primary(channel_id, "reply") else { return false };
        self.with_message_fallback("reply", None, |sender_id| Outgoing::post("chat/messages", &[], json!({
            "broadcaster_id": broadcaster_id, "sender_id": sender_id, "message": message, "reply_parent_message_id": reply_parent_message_id,
        }))).await
    }

    /// TS `announce` in the primary channel; `color` is `primary`, `blue`, `green`, `orange` or `purple`.
    pub async fn announce(&self, message: &str, color: &str, account: Option<&str>) -> bool {
        let Some(broadcaster_id) = self.broadcaster_or_primary(None, "announce") else { return false };
        // The announcing user is the moderator; the message account has to be one in the channel.
        self.with_message_fallback("announce", account, |sender_id| Outgoing::post("chat/announcements",
            &[("broadcaster_id", &broadcaster_id), ("moderator_id", sender_id)], json!({"message": message, "color": color}))).await
    }

    /// TS `sendDm`: a whisper to a user given by login or id.
    pub async fn send_dm(&self, user: &str, message: &str, account: Option<&str>) -> bool {
        let query = user.trim().trim_start_matches('@');
        if query.is_empty() { crate::internal::log::warn("twitch send dm skipped: user is empty"); return false; }
        let looked_up = if query.chars().all(|c| c.is_ascii_digit()) { self.user_by_id(query).await } else { self.user_by_login(query).await };
        let target = match looked_up {
            Ok(Some(user)) => user["id"].as_str().unwrap_or_default().to_owned(),
            Ok(None) => { crate::internal::log::warn(&format!("twitch send dm skipped: user not found ({query})")); return false; }
            Err(error) => { crate::internal::log::warn(&format!("twitch send dm user lookup failed for {query}: {error:#}")); return false; }
        };
        self.with_message_fallback("send dm", account, |sender_id| Outgoing::post("whispers",
            &[("from_user_id", sender_id), ("to_user_id", &target)], json!({"message": message}))).await
    }
    // TODO: Bans, timeouts, chat settings, VIP/moderator operations.
    // TODO: Twitch data polling, chatter lists, follower/subscription info, user permissions.
    // TODO: Chat commands, channel point and other EventSub handlers are intentionally not active.
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accounts_normalize_like_ts() {
        assert_eq!(Account::normalize(Some(" Streamer ")), Account::Control);
        assert_eq!(Account::normalize(Some("control")), Account::Control);
        assert_eq!(Account::normalize(Some("message")), Account::Message);
        assert_eq!(Account::normalize(None), Account::Message);
        assert_eq!(Account::normalize(Some("anything")), Account::Message);
    }
}
