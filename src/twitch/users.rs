//! Twitch user lookups for macros and commands (TS helper/TwitchUserInfoHelper.ts and
//! helper/TwitchUserVariableHelper.ts): the `${user}` / `${gifter}` objects.
use super::{data::iso_date, sub_months, TwitchClient};
use crate::internal::log;
use anyhow::{bail, Result};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::{collections::HashMap, sync::{Arc, Mutex, OnceLock}, time::{Duration, Instant, SystemTime, UNIX_EPOCH}};
use tokio::sync::OnceCell;

const USER_OBJECT_CACHE_TTL: Duration = Duration::from_secs(30);
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

fn now_ms() -> i64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0) }

/// TS `daysSince`: whole days since an ISO date, never negative; `None` if unknown/unparsable.
fn days_since(value: &Value, now_ms: i64) -> Option<i64> {
    let date = chrono::DateTime::parse_from_rfc3339(value.as_str()?).ok()?;
    Some(((now_ms - date.timestamp_millis()) / DAY_MS).max(0))
}

fn iso_or_null(value: &Value) -> Value {
    value.as_str().map(|text| iso_date(text).map(Value::String).unwrap_or_else(|| value.clone())).unwrap_or(Value::Null)
}

/// TS `gifterDisplayName ?? gifterName ?? null` of a Helix subscription.
fn gifter_name(subscription: &Value) -> Value {
    [&subscription["gifter_name"], &subscription["gifter_login"]].into_iter().find(|name| !name.is_null()).cloned().unwrap_or(Value::Null)
}

/// What Helix told about a user's relation to the primary channel. `None` = unknown (a request
/// failed, e.g. missing scope); `follow`/`subscription` use `None` for both "no" and "unknown".
struct Relation { follow: Option<Value>, subscription: Option<Value>, is_mod: Option<bool>, is_vip: Option<bool> }

async fn relation_raw(client: &TwitchClient, user_id: &str, moderation: bool) -> Relation {
    let Some(broadcaster) = client.primary_channel_id().filter(|_| !user_id.is_empty()) else {
        return Relation { follow: None, subscription: None, is_mod: None, is_vip: None };
    };
    let is_broadcaster = user_id == broadcaster;
    let check = moderation && !is_broadcaster;
    let (follow, subscription, is_mod, is_vip) = tokio::join!(
        client.channel_follower(broadcaster, user_id),
        client.subscriber(broadcaster, user_id),
        async { if check { client.is_moderator(broadcaster, user_id).await.ok() } else { is_broadcaster.then_some(false) } },
        async { if check { client.is_vip(broadcaster, user_id).await.ok() } else { is_broadcaster.then_some(false) } },
    );
    Relation { follow: follow.ok().flatten(), subscription: subscription.ok().flatten(), is_mod, is_vip }
}

/// TS `getTwitchUserRelation`, in the camelCase shape used by command user params.
async fn relation(client: &TwitchClient, user: &Value) -> Map<String, Value> {
    let id = user["id"].as_str().unwrap_or_default();
    let Relation { follow, subscription, is_mod, is_vip } = relation_raw(client, id, true).await;
    let followed_at = follow.as_ref().map(|follow| iso_or_null(&follow["followed_at"])).unwrap_or(Value::Null);
    let tier = subscription.as_ref().and_then(|sub| sub["tier"].as_str()).and_then(|tier| tier.parse::<f64>().ok()).filter(|tier| *tier > 0.0);
    let now = now_ms();
    let fields = [
        ("isBroadcaster", json!(client.primary_channel_id().is_some_and(|broadcaster| broadcaster == id))),
        ("isMod", json!(is_mod)),
        ("isVip", json!(is_vip)),
        ("isFollowing", json!(follow.is_some())),
        ("followedAt", followed_at.clone()),
        ("followDays", json!(days_since(&followed_at, now))),
        ("isSubscriber", json!(subscription.is_some())),
        ("subTier", json!(tier.map(|tier| (tier / 1000.0).round() as i64))),
        ("subMonths", json!(subscription.as_ref().and_then(|_| sub_months::months(id)))),
        ("subIsGift", json!(subscription.as_ref().is_some_and(|sub| sub["is_gift"] == true))),
        ("subGifterName", subscription.as_ref().map(gifter_name).unwrap_or(Value::Null)),
        ("accountAgeDays", json!(days_since(&iso_or_null(&user["created_at"]), now))),
    ];
    fields.into_iter().map(|(key, value)| (key.to_owned(), value)).collect()
}

/// TS `buildTwitchUserObject`: the full user object of a Helix user.
pub async fn build_user_object(client: &TwitchClient, user: &Value) -> Value {
    let id = user["id"].as_str().unwrap_or_default();
    let (game_name, relation) = tokio::join!(
        async {
            match client.stream_by_user_id(id).await {
                Ok(stream) => stream.and_then(|stream| stream["game_name"].as_str().map(str::to_owned)).unwrap_or_default(),
                Err(_) => {
                    log::warn(&format!("failed to fetch category for twitch user {}", user["display_name"].as_str().unwrap_or(id)));
                    String::new()
                }
            }
        },
        relation(client, user),
    );
    let mut object = Map::new();
    for (key, value) in [
        ("id", user["id"].clone()), ("name", user["login"].clone()), ("displayName", user["display_name"].clone()),
        ("description", user["description"].clone()), ("profilePictureUrl", user["profile_image_url"].clone()),
        ("broadcasterType", user["broadcaster_type"].clone()), ("creationDate", iso_or_null(&user["created_at"])),
        ("gameName", Value::String(game_name)),
    ] { object.insert(key.to_owned(), value); }
    object.extend(relation);
    Value::Object(object)
}

/// A user by numeric id (tried first when the query is all digits) or login.
async fn lookup(client: &TwitchClient, query: &str) -> Result<Option<Value>> {
    if query.chars().all(|c| c.is_ascii_digit()) {
        if let Some(user) = client.user_by_id(query).await? { return Ok(Some(user)); }
    }
    client.user_by_login(query).await
}

/// Normalizes `@name` / id queries like TS: trimmed, one leading `@` removed.
fn clean_query(login_or_id: &str) -> &str {
    let query = login_or_id.trim();
    query.strip_prefix('@').unwrap_or(query)
}

type Cached = Arc<OnceCell<Result<Option<Value>, String>>>;
static USER_OBJECTS: OnceLock<Mutex<HashMap<String, (Instant, Cached)>>> = OnceLock::new();

/// TS `getTwitchUserObject`: looks a user up by id or login and builds the full object.
/// Results are cached for 30s so several macros for the same event share the API calls;
/// failures are not cached.
pub async fn get_user_object(client: &TwitchClient, login_or_id: &str) -> Result<Option<Value>> {
    let query = clean_query(login_or_id);
    if query.is_empty() { return Ok(None); }
    let key = query.to_lowercase();
    let cell = {
        let mut cache = USER_OBJECTS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if cache.len() > 500 { cache.retain(|_, (expires, _)| *expires > now); }
        match cache.get(&key) {
            Some((expires, cell)) if *expires > now => cell.clone(),
            _ => {
                let cell = Cached::default();
                cache.insert(key.clone(), (now + USER_OBJECT_CACHE_TTL, cell.clone()));
                cell
            }
        }
    };
    let result = cell.get_or_init(|| async {
        match lookup(client, query).await {
            Ok(Some(user)) => Ok(Some(build_user_object(client, &user).await)),
            Ok(None) => Ok(None),
            Err(error) => Err(format!("{error:#}")),
        }
    }).await;
    if result.is_err() {
        USER_OBJECTS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
    }
    result.clone().map_err(|message| anyhow::anyhow!(message))
}

/// TS `getTwitchUserInfo`: the lighter user info (with follow and subscription) used by the API.
pub async fn get_user_info(client: &TwitchClient, login_or_id: &str) -> Result<Option<Value>> {
    let query = clean_query(login_or_id);
    if query.is_empty() { bail!("missing user"); }
    let Some(user) = lookup(client, query).await.inspect_err(|_| log::warn(&format!("twitch user info lookup failed for {query}")))? else { return Ok(None) };
    let id = user["id"].as_str().unwrap_or_default();
    let Relation { follow, subscription, .. } = relation_raw(client, id, false).await;
    Ok(Some(json!({
        "id": user["id"], "login": user["login"], "display_name": user["display_name"], "description": user["description"],
        "broadcaster_type": user["broadcaster_type"], "profile_image_url": user["profile_image_url"],
        "offline_image_url": user["offline_image_url"], "created_at": iso_or_null(&user["created_at"]),
        "follow": follow.map(|follow| json!({"followed_at": iso_or_null(&follow["followed_at"])})),
        "subscription": subscription.map(|sub| json!({
            "tier": sub["tier"].as_str().unwrap_or_default(),
            "is_gift": sub["is_gift"] == true,
            "gifter_id": sub["gifter_id"],
            "gifter_name": gifter_name(&sub),
            "months": sub_months::months(id),
        })),
    })))
}

/// Fetch only the avatar URLs needed by a visible page of users.
async fn profile_images(data: &Value) -> Result<Value> {
    let Some(ids) = data["ids"].as_array() else { bail!("ids must be an array") };
    if ids.len() > 100 { bail!("at most 100 user IDs are allowed") }

    let mut ids: Vec<_> = ids.iter().filter_map(Value::as_str)
        .filter(|id| !id.is_empty() && id.len() <= 32 && id.bytes().all(|byte| byte.is_ascii_digit()))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() { return Ok(json!({"avatars": {}})) }

    let Some(client) = super::client() else { bail!("twitch is not connected") };
    let query: Vec<_> = ids.into_iter().map(|id| ("id", id)).collect();
    let response = client.helix(reqwest::Method::GET, "users", &query, None).await?;
    let avatars: Map<String, Value> = response["data"].as_array().into_iter().flatten()
        .filter_map(|user| {
            let id = user["id"].as_str()?;
            let url = user["profile_image_url"].as_str().filter(|url| !url.is_empty())?;
            Some((id.to_owned(), json!(url)))
        }).collect();
    Ok(json!({"avatars": avatars}))
}

pub(super) fn register_apis() -> Result<(), String> {
    use crate::{abstracts::api::FnApi, server::apis::register};
    register(FnApi::post("twitch/profile-images", "twitch_profile_images", |data| async move {
        profile_images(&data).await.unwrap_or_else(|error| json!({"error": true, "message": error.to_string()}))
    }))
}

// --- ${user} / ${gifter} (TwitchUserVariableHelper) ---------------------------------

/// Root name -> the id fields that identify that user in event/command/channel point payloads, in order.
const USER_ROOTS: &[(&str, &[&str])] = &[("user", &["userId", "chatterId", "gifterId"]), ("gifter", &["gifterId"])];

struct FoundUser { id: String, prefix: String, scope: Map<String, Value> }

fn find_user_id(variables: &Map<String, Value>, fields: &[&str]) -> Option<FoundUser> {
    let scopes: Vec<&Map<String, Value>> = [Some(variables), variables.get("event").and_then(Value::as_object), variables.get("context").and_then(Value::as_object)]
        .into_iter().flatten().collect();
    for field in fields {
        for scope in &scopes {
            let Some(value) = scope.get(*field).filter(|value| !value.is_null()) else { continue };
            let id = match value { Value::String(text) => text.trim().to_owned(), other => other.to_string() };
            if !id.is_empty() {
                return Some(FoundUser { id, prefix: field.strip_suffix("Id").unwrap_or(field).to_owned(), scope: (*scope).clone() });
            }
        }
    }
    None
}

/// Minimal object from the payload itself, used when the Twitch lookup fails
/// (e.g. simulated events with made-up ids).
fn fallback_user(found: &FoundUser) -> Value {
    let get = |suffix: &str| found.scope.get(&format!("{}{suffix}", found.prefix)).filter(|value| !value.is_null()).cloned();
    json!({
        "id": found.id,
        "name": get("Name").or_else(|| get("Login")).unwrap_or(json!("")),
        "displayName": get("DisplayName").or_else(|| get("Name")).unwrap_or(json!("")),
    })
}

fn is_referenced(text: &str, root: &str) -> bool {
    Regex::new(&format!(r"\$\{{\s*{}\s*(?:[.}}])", regex::escape(root))).is_ok_and(|pattern| pattern.is_match(text))
}

/// TS `attachTwitchUserVariables`: adds `${user}` / `${gifter}` objects, but only when one of the
/// sources (macro tasks, asset config, ...) references them, so events like chat messages do not
/// cost Twitch API calls for nothing. Existing variables are never overwritten.
pub async fn attach_user_variables(variables: &mut Map<String, Value>, sources: &[Value]) {
    let text = serde_json::to_string(sources).unwrap_or_default();
    if !text.contains("${") { return; }
    for (root, fields) in USER_ROOTS {
        if variables.contains_key(*root) || !is_referenced(&text, root) { continue; }
        let Some(found) = find_user_id(variables, fields) else { continue };
        let user = match super::client() {
            Some(client) => match get_user_object(&client, &found.id).await {
                Ok(user) => user,
                Err(error) => { log::warn(&format!("failed to load twitch user {} for ${{{root}}}: {error:#}", found.id)); None }
            },
            None => { log::warn(&format!("failed to load twitch user {} for ${{{root}}}: twitch api is not ready", found.id)); None }
        };
        variables.insert((*root).to_owned(), user.unwrap_or_else(|| fallback_user(&found)));
    }
}

/// TS `getExampleTwitchUserObject`: the example user of the template variable editor.
pub fn example_user_object(overrides: Map<String, Value>) -> Value {
    let mut user = json!({
        "id": "987654321", "name": "testuser", "displayName": "TestUser", "description": "", "profilePictureUrl": "", "broadcasterType": "",
        "creationDate": "2020-01-01T00:00:00.000Z", "gameName": "", "isBroadcaster": false, "isMod": false, "isVip": false, "isFollowing": true,
        "followedAt": "2023-01-01T00:00:00.000Z", "followDays": 365, "isSubscriber": true, "subTier": 1, "subMonths": 6, "subIsGift": false,
        "subGifterName": null, "accountAgeDays": 1000,
    });
    for (key, value) in overrides { user[key] = value; }
    user
}

/// TS `addExampleTwitchUserVariables`: example `${user}` / `${gifter}` objects for every root the payload can provide.
pub fn add_example_user_variables(payload: &mut Map<String, Value>) {
    for (root, fields) in USER_ROOTS {
        if payload.contains_key(*root) { continue; }
        let Some(found) = find_user_id(payload, fields) else { continue };
        let overrides: Map<String, Value> = fallback_user(&found).as_object().cloned().unwrap_or_default().into_iter().filter(|(_, value)| crate::macros::js::truthy(value)).collect();
        payload.insert((*root).to_owned(), example_user_object(overrides));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn profile_images_reject_oversized_batches_and_skip_empty_queries() {
        assert!(profile_images(&json!({"ids": vec!["1"; 101]})).await.is_err());
        assert_eq!(
            profile_images(&json!({"ids": ["", "not-an-id", null]})).await.unwrap(),
            json!({"avatars": {}}),
        );
    }

    fn map(value: Value) -> Map<String, Value> { value.as_object().unwrap().clone() }

    #[test]
    fn days_since_floors_and_never_goes_negative() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-20T12:00:00Z").unwrap().timestamp_millis();
        assert_eq!(days_since(&json!("2026-12-18T13:00:00Z"), now), Some(1));
        assert_eq!(days_since(&json!("2027-01-01T00:00:00Z"), now), Some(0));
        assert_eq!((days_since(&Value::Null, now), days_since(&json!("garbage"), now)), (None, None));
    }

    #[test]
    fn user_id_search_follows_field_then_scope_order() {
        let variables = map(json!({"event": {"gifterId": "9", "gifterName": "g"}, "chatterId": "5", "userId": null}));
        let found = find_user_id(&variables, USER_ROOTS[0].1).unwrap();
        // userId is null everywhere, so chatterId (top level) wins over gifterId (in event).
        assert_eq!((found.id.as_str(), found.prefix.as_str()), ("5", "chatter"));
        let gifter = find_user_id(&variables, USER_ROOTS[1].1).unwrap();
        assert_eq!((gifter.id.as_str(), gifter.prefix.as_str()), ("9", "gifter"));
        assert!(find_user_id(&map(json!({"userId": "  "})), &["userId"]).is_none());
    }

    #[test]
    fn fallback_user_uses_payload_names() {
        let found = find_user_id(&map(json!({"userId": "1", "userName": "login", "userDisplayName": "Shown"})), &["userId"]).unwrap();
        assert_eq!(fallback_user(&found), json!({"id": "1", "name": "login", "displayName": "Shown"}));
        let bare = find_user_id(&map(json!({"userId": "2", "userName": "only"})), &["userId"]).unwrap();
        assert_eq!(fallback_user(&bare), json!({"id": "2", "name": "only", "displayName": "only"}));
    }

    #[test]
    fn references_are_detected_like_ts() {
        assert!(is_referenced("hi ${user.displayName}", "user") && is_referenced("${ user }", "user"));
        assert!(!is_referenced("${username}", "user") && !is_referenced("${event.user}", "user"));
        assert!(!is_referenced("${user.x}", "gifter"));
    }

    #[tokio::test]
    async fn attach_only_when_referenced_and_never_overwrites() {
        let sources = [json!([{"data": {"text": "hello ${user.displayName}"}}])];
        let mut variables = map(json!({"userId": "1", "userName": "n", "userDisplayName": "N"}));
        attach_user_variables(&mut variables, &sources).await; // no client in tests: fallback object
        assert_eq!(variables["user"], json!({"id": "1", "name": "n", "displayName": "N"}));
        assert!(!variables.contains_key("gifter"));

        let mut own = map(json!({"userId": "1", "user": "mine"}));
        attach_user_variables(&mut own, &sources).await;
        assert_eq!(own["user"], "mine");

        let mut unreferenced = map(json!({"userId": "1"}));
        attach_user_variables(&mut unreferenced, &[json!([{"data": "plain"}])]).await;
        assert!(!unreferenced.contains_key("user"));
    }
}
