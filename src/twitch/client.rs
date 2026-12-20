use super::auth::{AuthKind, TwitchAuth};
use anyhow::{Context, Result, bail};
use reqwest::{Client as HttpClient, Method};
use serde_json::{Value, json};
use std::sync::Mutex;

pub struct TwitchClient {
    http: HttpClient,
    auth: TwitchAuth,
    /// Access tokens change when they are refreshed; read them through `token()`.
    control_token: Mutex<String>,
    message_token: Mutex<Option<String>>,
    /// User id of the control token (the moderator for follower/moderation subscriptions).
    pub control_user_id: String,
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
            message_token: Mutex::new(None), control_user_id: String::new(), channels: config.channels.clone(),
        };
        let validated = instance.validate_token(&instance.token(false)).await.context("Twitch control auth validation failed")?;
        instance.control_user_id = validated["user_id"].as_str().unwrap_or_default().to_owned();
        crate::internal::log::success("Twitch control auth validated");
        if let Some(message) = instance.auth.usable_token(AuthKind::Message).await? {
            match instance.validate_token(&message.access_token).await {
                Ok(_) => {
                    *instance.message_token.lock().unwrap() = Some(message.access_token);
                    crate::internal::log::success("Twitch message auth validated");
                }
                Err(e) => crate::internal::log::warn(&format!("Twitch message auth unavailable; using control auth: {e}")),
            }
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
    /// a new token is available. Without a client secret nothing can be refreshed.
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
    pub async fn send_chat_message(&self, broadcaster_id: &str, message: &str, reply_to: Option<&str>) -> Result<Value> {
        let sender_id = self.validate_token(&self.token(true)).await?
            .get("user_id").and_then(Value::as_str).context("Twitch token has no user_id")?.to_string();
        let mut body = json!({"broadcaster_id": broadcaster_id, "sender_id": sender_id, "message": message});
        if let Some(reply) = reply_to { body["reply_parent_message_id"] = json!(reply); }
        // Attempt message auth first; if the API rejects it, retry under control auth.
        if self.message_token.lock().unwrap().is_some() {
            match self.api(Method::POST, "chat/messages", &[], Some(body.clone()), true).await {
                Ok(v) => return Ok(v),
                Err(e) => crate::internal::log::warn(&format!("Twitch message auth send failed, retrying control auth: {e}")),
            }
            let control_id = self.validate_token(&self.token(false)).await?
                .get("user_id").and_then(Value::as_str).context("Control token has no user_id")?.to_string();
            body["sender_id"] = json!(control_id);
        }
        self.api(Method::POST, "chat/messages", &[], Some(body), false).await
    }
    // TODO: Announcements, whispers, bans, timeouts, chat settings, VIP/moderator operations.
    // TODO: Twitch data polling, chatter lists, follower/subscription info, user permissions.
    // TODO: Chat commands, channel point and other EventSub handlers are intentionally not active.
}
