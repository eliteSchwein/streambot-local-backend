//! The website API (TS WebsiteClient): `[api website]` of the `.env` gives the base URL, the slug
//! and the token; every request names a `method`. Ads (TS `getAdData`, `AdApi`, `updateAdData`).
use crate::{abstracts::api::FnApi, config, internal::{log, runtime}, macros::js, server::{apis::register, registry}};
use serde_json::{json, Value};
use std::sync::{LazyLock, Mutex};

static HTTP: LazyLock<reqwest::Client> = LazyLock::new(reqwest::Client::new);
static ADS: Mutex<Value> = Mutex::new(Value::Null);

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

/// TS `getAdData`: the cached answer, or a fresh one when forced or empty.
async fn ad_data(force: bool) -> Option<Value> {
    let cached = ADS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if !force && cached.as_object().is_some_and(|ads| !ads.is_empty()) { return Some(cached); }
    let fresh = request_api("getAd").await?;
    *ADS.lock().unwrap_or_else(|e| e.into_inner()) = fresh.clone();
    Some(fresh)
}

/// TS `updateAdData`: refreshes the ad schedule and tells the overlay.
pub async fn update_ads() {
    match ad_data(true).await.map(|data| data["ads"].clone()).filter(|ads| !ads.is_null()) {
        Some(ads) => registry::notify("notify_ads", ads),
        None => log::warn("ads fetch failed: no ad data"),
    }
}

/// The refresh in the background (TS `void updateAdData()`).
pub fn spawn_update_ads() { runtime::spawn(update_ads()); }

pub fn register_apis() -> Result<(), String> {
    register(FnApi::get("ads", "get_ads", |_| async move {
        match ad_data(false).await.map(|data| data["ads"].clone()).filter(|ads| !ads.is_null()) {
            Some(ads) => { registry::notify("notify_ads", ads.clone()); ads }
            None => { log::warn("ads fetch failed:"); Value::Null }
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
