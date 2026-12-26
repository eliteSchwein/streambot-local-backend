//! Users of the database (TS UserDatabaseHelper, `api/Users/*`): who chatted, their notes and the
//! assets played on their first message per stream.
use super::{events, notify, query, query_one, row_json, Client, GenericClient};
use crate::{abstracts::api::FnApi, internal::log, macros::js, overlay::assets, server::apis::register, twitch::{self, events::trigger_configured_event}};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Map, Value};

#[derive(Clone, Default, Debug, PartialEq)]
pub struct UserIdentity { pub id: String, pub login: String, pub display_name: String }

impl UserIdentity {
    pub fn from_value(value: &Value) -> Self {
        let text = |key: &str| value.get(key).filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default();
        Self { id: text("id"), login: text("login"), display_name: text("display_name") }
    }
}

const UPSERT: &str = "
    INSERT INTO users (id, login, display_name)
    VALUES ($1, $2, $3)
    ON CONFLICT (id) DO UPDATE SET
        login = COALESCE(NULLIF(EXCLUDED.login, ''), users.login),
        display_name = COALESCE(NULLIF(EXCLUDED.display_name, ''), users.display_name),
        updated_at = CASE
            WHEN users.login IS DISTINCT FROM COALESCE(NULLIF(EXCLUDED.login, ''), users.login)
              OR users.display_name IS DISTINCT FROM COALESCE(NULLIF(EXCLUDED.display_name, ''), users.display_name)
            THEN now() ELSE users.updated_at END
    RETURNING (xmax = 0) AS inserted";

/// Stores or updates a user on `client`; `true` when the user is new, then `event_user_new` fires
/// with `source` (chat, watch_time, twitch_event, lookup, admin, other).
pub async fn upsert_with(client: &impl GenericClient, user: &UserIdentity, source: &str) -> Result<bool> {
    let id = user.id.trim().to_owned();
    if id.is_empty() { bail!("user id is required"); }
    let login = user.login.trim().to_lowercase();
    let display_name = Some(user.display_name.trim()).filter(|name| !name.is_empty()).map_or_else(|| login.clone(), str::to_owned);
    // Known names are kept when only the id is known (e.g. a macro called with an id).
    let inserted = row_json(client, UPSERT, &[&id, &login, &display_name]).await?.is_some_and(|row| row["inserted"] == json!(true));
    notify::users_changed([id.as_str()]);
    if inserted { events::user_new(UserIdentity { id, login, display_name }, source); }
    Ok(inserted)
}

pub async fn upsert(user: &UserIdentity, source: &str) -> Result<bool> { upsert_with(&super::connection().await?, user, source).await }

/// TS `resolveUser`: `@name`, `name` or a numeric Twitch id. Unknown logins are looked up on Twitch and stored.
pub async fn resolve(identifier: &str) -> Option<UserIdentity> {
    let value = identifier.trim();
    let value = value.strip_prefix('@').unwrap_or(value);
    if value.is_empty() { return None; }
    let known = query_one("SELECT id, login, display_name FROM users WHERE id = $1 OR lower(login) = lower($1) ORDER BY (id = $1) DESC LIMIT 1", &[&value]).await.ok().flatten();
    if let Some(known) = known { return Some(UserIdentity::from_value(&known)); }
    let client = twitch::client()?;
    let user = if value.chars().all(|c| c.is_ascii_digit()) { client.user_by_id(value).await } else { client.user_by_login(&value.to_lowercase()).await };
    match user {
        Ok(Some(user)) => {
            let identity = UserIdentity { id: js::to_string(&user["id"]), login: js::to_string(&user["login"]), display_name: js::to_string(&user["display_name"]) };
            upsert(&identity, "lookup").await.ok()?;
            Some(identity)
        }
        Ok(None) => None,
        Err(error) => { log::warn(&format!("twitch user lookup failed for {value}")); log::warn(&format!("{error:#}")); None }
    }
}

// --- chat message tracking ------------------------------------------------------------------

/// The assets of a user, played in the configured order on the first message of a stream.
async fn play_user_assets(user: &UserIdentity, variables: Map<String, Value>) -> Result<()> {
    let settings = query_one("SELECT assets_enabled FROM users WHERE id = $1", &[&user.id]).await?;
    if settings.is_none_or(|row| row["assets_enabled"] != json!(true)) { return Ok(()); }
    let rows = query("SELECT asset FROM user_assets WHERE user_id = $1 AND enabled ORDER BY position, id", &[&user.id]).await?;
    for row in rows {
        let asset = js::to_string(&row["asset"]);
        if !assets::has_content(&asset).await { continue; }
        let name = if user.display_name.is_empty() { &user.login } else { &user.display_name };
        log::regular(&format!("first message this stream from {name}: play {asset}"));
        trigger_configured_event(&asset, variables.clone(), Some(format!("Greeting: {name}"))).await;
    }
    Ok(())
}

/// Called for every chat message of the primary channel (the Message event object). Never fails.
pub async fn track_chat_message(event: &Value) {
    if !super::is_ready() { return; }
    let user_id = event.get("chatterId").filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default();
    if user_id.is_empty() { return; }
    let Some(client) = twitch::client() else { return };
    // The bot accounts are ignored.
    if client.is_own_auth_user_id(&user_id) { return; }
    // Shared chat: messages that originate from another channel.
    let source = event.get("sourceBroadcasterId").filter(|v| js::truthy(v)).map(js::to_string).unwrap_or_default();
    if !source.is_empty() && Some(source.as_str()) != client.primary_channel_id() { return; }
    let text = |key: &str| event.get(key).filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default();
    let login = text("chatterName");
    let user = UserIdentity { id: user_id.clone(), display_name: if event["chatterDisplayName"].is_null() { login.clone() } else { text("chatterDisplayName") }, login };
    if let Err(error) = track(&user, event).await {
        log::warn("failed to track chat message in user database");
        log::warn(&format!("{error:#}"));
    }
}

async fn track(user: &UserIdentity, event: &Value) -> Result<()> {
    let text = |key: &str| event.get(key).filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default();
    let is_new = upsert(user, "chat").await?;
    let counted = query_one("UPDATE users SET message_count = message_count + 1, last_seen_at = now() WHERE id = $1 RETURNING message_count", &[&user.id]).await?;
    super::currencies::award_message_rewards(&user.id).await?;

    let stream_id = twitch::data::cached_stream().and_then(|stream| stream.get("id").filter(|id| js::truthy(id)).map(js::to_string)).unwrap_or_default();
    if stream_id.is_empty() { return Ok(()); }
    // Atomic "first message in this stream" check, also survives restarts.
    let first = query_one("UPDATE users SET last_greeted_stream_id = $2 WHERE id = $1 AND last_greeted_stream_id IS DISTINCT FROM $2 RETURNING id", &[&user.id, &stream_id]).await?;
    if first.is_none() { return Ok(()); }
    // Fires for everybody; the personal greeting assets are separate.
    events::user_first_message(user.clone(), events::FirstMessage {
        message_id: text("messageId"), message_text: text("messageText"),
        message_count: counted.as_ref().and_then(|row| row["message_count"].as_i64()).unwrap_or(1), is_new_user: is_new,
    });
    let variables = json!({
        "userId": user.id, "userName": user.login, "userDisplayName": user.display_name,
        "chatterId": user.id, "chatterName": user.login, "chatterDisplayName": user.display_name,
        "messageId": text("messageId"), "messageText": text("messageText"),
        "event": {"userId": user.id, "userName": user.login, "userDisplayName": user.display_name, "messageText": text("messageText")},
    });
    play_user_assets(user, variables.as_object().cloned().unwrap_or_default()).await
}

// --- admin ----------------------------------------------------------------------------------

/// TS `listUsers`.
pub async fn list(options: &Value) -> Result<Value> {
    let search = options.get("search").filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default();
    let search = search.trim().trim_start_matches('@').to_owned();
    let number = |key: &str| options.get(key).map_or(0.0, js::to_number);
    let limit = (if number("limit").is_nan() || number("limit") == 0.0 { 50.0 } else { number("limit") }).clamp(1.0, 200.0) as i64;
    let offset = (if number("offset").is_nan() { 0.0 } else { number("offset") }).max(0.0) as i64;
    let order = match options["sort"].as_str() { Some("messages") => "u.message_count DESC", Some("name") => "lower(u.display_name)", _ => "u.last_seen_at DESC" };
    let filter = if search.is_empty() { "" } else { "WHERE u.id = $3 OR u.login ILIKE '%' || $3 || '%' OR u.display_name ILIKE '%' || $3 || '%'" };
    let sql = format!("
        SELECT u.id, u.login, u.display_name, u.message_count, u.assets_enabled, u.last_seen_at, u.first_seen_at,
               (SELECT count(*) FROM user_assets a WHERE a.user_id = u.id)::int AS asset_count,
               COALESCE((
                   SELECT jsonb_object_agg(c.key, b.balance)
                   FROM balances b JOIN currencies c ON c.id = b.currency_id
                   WHERE b.user_id = u.id
               ), '{{}}'::jsonb) AS balances,
               count(*) OVER () AS total
        FROM users u
        {filter}
        ORDER BY {order}
        LIMIT $1 OFFSET $2");
    let rows = if search.is_empty() { query(&sql, &[&limit, &offset]).await? } else { query(&sql, &[&limit, &offset, &search]).await? };
    let total = rows.first().and_then(|row| row["total"].as_i64()).unwrap_or(0);
    let users: Vec<Value> = rows.into_iter().map(|mut row| { if let Some(map) = row.as_object_mut() { map.shift_remove("total"); } row }).collect();
    Ok(json!({"total": total, "users": users}))
}

/// TS `getUserDetail`.
pub async fn detail(id: &str) -> Result<Option<Value>> {
    let Some(user) = query_one("SELECT * FROM users WHERE id = $1", &[&id]).await? else { return Ok(None) };
    let assets = query("SELECT asset, enabled FROM user_assets WHERE user_id = $1 ORDER BY position, id", &[&id]).await?;
    let balances = query("
        SELECT c.id AS currency_id, c.key, c.name, COALESCE(b.balance, c.starting_balance) AS balance
        FROM currencies c
        LEFT JOIN balances b ON b.currency_id = c.id AND b.user_id = $1
        ORDER BY c.id", &[&id]).await?;
    let transactions = query("
        SELECT t.id, c.key, t.delta, t.balance_after, t.reason, t.created_at
        FROM currency_transactions t JOIN currencies c ON c.id = t.currency_id
        WHERE t.user_id = $1
        ORDER BY t.created_at DESC
        LIMIT 50", &[&id]).await?;
    Ok(Some(json!({"user": user, "assets": assets, "balances": balances, "transactions": transactions})))
}

/// The assets of an update: a name, or `{asset, enabled}`; empty names are dropped.
fn asset_entries(value: &Value) -> Option<Vec<(String, bool)>> {
    let list = value.as_array()?;
    Some(list.iter().map(|entry| match entry {
        Value::String(name) => (name.clone(), true),
        other => (other.get("asset").filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default().trim().to_owned(), other.get("enabled") != Some(&Value::Bool(false))),
    }).filter(|(name, _)| !name.is_empty()).collect())
}

/// TS `updateUser`: notes, `assets_enabled` and the asset list.
pub async fn update(id: &str, data: &Value) -> Result<Option<Value>> {
    let assets = asset_entries(&data["assets"]);
    let notes = data.get("notes").filter(|v| !v.is_null()).map(js::to_string);
    let enabled = data.get("assets_enabled").filter(|v| !v.is_null()).map(js::truthy);
    let mut client: Client = super::connection().await?;
    let transaction = client.transaction().await?;
    let updated = transaction.execute("UPDATE users SET notes = COALESCE($2, notes), assets_enabled = COALESCE($3, assets_enabled), updated_at = now() WHERE id = $1", &[&id, &notes, &enabled]).await?;
    if updated == 0 { return Err(anyhow!("user not found")); }
    if let Some(assets) = assets {
        transaction.execute("DELETE FROM user_assets WHERE user_id = $1", &[&id]).await?;
        let mut seen: Vec<&str> = Vec::new();
        for (name, enabled) in &assets {
            if seen.contains(&name.as_str()) { continue; }
            let position = seen.len() as i32;
            seen.push(name);
            transaction.execute("INSERT INTO user_assets (user_id, asset, enabled, position) VALUES ($1, $2, $3, $4)", &[&id, name, enabled, &position]).await?;
        }
    }
    transaction.commit().await?;
    notify::users_changed([id]);
    detail(id).await
}

/// TS `deleteUser`.
pub async fn delete(id: &str) -> Result<()> {
    query("DELETE FROM users WHERE id = $1", &[&id]).await?;
    query("UPDATE interaction_log SET user_id = NULL, user_name = '' WHERE user_id = $1", &[&id]).await?;
    notify::user_deleted(id);
    Ok(())
}

/// TS `resetGreetings`: forgets who was greeted in the current stream, so assets play again.
pub async fn reset_greetings() -> Result<()> { query("UPDATE users SET last_greeted_stream_id = NULL WHERE last_greeted_stream_id IS NOT NULL", &[]).await.map(|_| ()) }

fn id_of(data: &Value) -> String { data.get("id").filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default() }

pub fn register_apis() -> Result<(), String> {
    register(FnApi::post("users/list", "users_list", |data| async move {
        list(&data).await.unwrap_or_else(|error| super::api_error(&error, "failed to list users"))
    }))?;
    register(FnApi::post("users/get", "users_get", |data| async move {
        let result: Result<Value> = async {
            let id = id_of(&data).trim().to_owned();
            if id.is_empty() { return Ok(json!({"error": "user id is required"})); }
            if data.get("create").is_some_and(js::truthy) {
                let user = UserIdentity { id: id.clone(), login: data.get("login").map(js::to_string).unwrap_or_default(), display_name: data.get("display_name").map(js::to_string).unwrap_or_default() };
                upsert(&user, "admin").await?;
            }
            Ok(detail(&id).await?.unwrap_or_else(|| json!({"error": "user not found"})))
        }.await;
        result.unwrap_or_else(|error| super::api_error(&error, "failed to load user"))
    }))?;
    register(FnApi::post("users/update", "users_update", |data| async move {
        match update(&id_of(&data), &data).await {
            Ok(detail) => detail.unwrap_or(Value::Null),
            Err(error) => super::api_error(&error, "failed to update user"),
        }
    }))?;
    register(FnApi::post("users/delete", "users_delete", |data| async move {
        match delete(&id_of(&data)).await { Ok(()) => json!({"status": "okay"}), Err(error) => super::api_error(&error, "failed to delete user") }
    }))?;
    register(FnApi::post("users/reset-greetings", "users_reset_greetings", |_| async move {
        match reset_greetings().await { Ok(()) => json!({"status": "okay"}), Err(error) => super::api_error(&error, "failed to reset greetings") }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assets_are_names_or_objects_without_empties() {
        assert_eq!(asset_entries(&json!(["a", {"asset": " b ", "enabled": false}, {"asset": ""}, {"enabled": true}])), Some(vec![("a".to_owned(), true), ("b".to_owned(), false)]));
        assert_eq!(asset_entries(&json!("x")), None);
        assert_eq!(asset_entries(&Value::Null), None);
    }

    #[test]
    fn identities_come_from_rows() {
        assert_eq!(UserIdentity::from_value(&json!({"id": "1", "login": "bob", "display_name": "Bob", "x": 1})), UserIdentity { id: "1".into(), login: "bob".into(), display_name: "Bob".into() });
        assert_eq!(UserIdentity::from_value(&json!({"id": 5})).id, "5");
    }
}
