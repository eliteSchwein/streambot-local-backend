//! The website API (TS WebsiteClient): `[api website]` of the `.env` gives the base URL, the slug
//! and the token; every request names a `method`.
use crate::{abstracts::api::{FnApi, api_error}, config, internal::log, macros::js, server::apis::register};
use serde_json::{json, Value};
use std::sync::LazyLock;

static HTTP: LazyLock<reqwest::Client> = LazyLock::new(reqwest::Client::new);

/// TS `generateBaseUrl`; `None` while the website is not configured.
fn url(slug: &str) -> Option<String> {
    let website = &config::try_get()?.api_website;
    if website.url.is_empty() || website.api_slug.is_empty() || website.token.is_empty() { return None; }
    Some(format!("{}{}&token={}&method={slug}", website.url, website.api_slug, website.token))
}

/// TS `requestApi`: the JSON answer, `None` when not configured or the request failed.
pub async fn request_api(slug: &str) -> Option<Value> {
    let url = url(slug)?;
    log::debug(&format!("request website api: {}", url.split("&token=").next().unwrap_or_default()));
    match HTTP.get(&url).send().await {
        Ok(response) => match response.json::<Value>().await {
            Ok(value) => Some(value),
            Err(error) => { log::warn(&format!("api request {slug} failed: {}", error.without_url())); None }
        },
        Err(error) => { log::warn(&format!("api request {slug} failed: {}", error.without_url())); None }
    }
}

pub fn register_apis() -> Result<(), String> {
    for (path, method) in [("games/all", "all_games"), ("games/current", "current_game")] {
        // Both TS endpoints return getGamesInfoData().
        register(FnApi::get(path, method, |_| async {
            request_api("getGames").await.and_then(|value| value.get("data").cloned()).unwrap_or_default()
        }))?;
    }
    register(FnApi::post("games/set", "set_game", |data| async move {
        if !js::truthy(&data["game_id"]) { return api_error("missing game id"); }
        let Some(client) = crate::twitch::client() else { return api_error("twitch is not connected"); };
        let id = js::to_string(&data["game_id"]);
        let game = match client.game_by_id(&id).await {
            Ok(Some(game)) => game,
            Ok(None) => return api_error("game_id invalid"),
            Err(error) => return api_error(error),
        };
        let Some(id) = game["id"].as_str() else { return api_error("game_id invalid"); };
        match client.update_channel_game(id).await {
            Ok(()) => Value::Null,
            Err(error) => api_error(error),
        }
    }))?;
    register(FnApi::post("web_request", "web_request", |data| async move {
        let field = |key: &str| data.get(key).filter(|v| js::truthy(v));
        let Some(target) = field("url") else { return json!({"error": "missing url"}) };
        let Some(attributes) = field("attributes") else { return json!({"error": "missing attributes"}) };
        // TS assigns instead of appending, so only the last attribute is sent.
        let last = attributes.as_array().and_then(|list| list.last()).map(|attribute| format!("&{}={}", js::to_string(&attribute["key"]), js::to_string(&attribute["value"]))).unwrap_or_default();
        request_api(&format!("{}{last}", js::to_string(target))).await.unwrap_or(Value::Null)
    }))
}
