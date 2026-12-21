//! Channel points (TS helper/ChannelPointHelper.ts, ChannelPointMacroTask, api/ChannelPoints/*).
//!
//! The config files in `channel_points/` are the source of truth: every file is a reward that is created
//! on Twitch when missing and enabled or disabled to match `enable_default` and the active category.
//! The active category's `channel_points` / `blocked_channel_points` selectors apply too (`category::active_entry`).
use super::{client, TwitchClient};
use crate::{internal::log, server::registry, twitch::moderation::{first, text}};
use anyhow::{Context, Result};
use reqwest::Method;
use serde_json::{json, Map, Value};
use std::{collections::HashSet, sync::{LazyLock, Mutex, MutexGuard}};

pub mod api;
pub mod config;

/// What TS kept in module variables.
#[derive(Default)]
struct State {
    /// Twitch rewards by title (TS `channelPoints`), in the order they were seen.
    rewards: Vec<(String, Value)>,
    active: Vec<Value>,
    all: Vec<Value>,
    /// Label -> macro of the local configs (TS `gameMacros`).
    macros: Map<String, Value>,
    /// Label -> config (TS `configuredChannelPoints`).
    configured: Map<String, Value>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Default::default);

fn state() -> MutexGuard<'static, State> { STATE.lock().unwrap_or_else(|error| error.into_inner()) }

pub fn active() -> Vec<Value> { state().active.clone() }

/// The panel payload `{active, all}` (TS `getChannelPointUpdatePayload`).
pub fn update_payload() -> Value { let state = state(); json!({"active": state.active, "all": state.all}) }

/// TS `getGameMacro`
#[allow(dead_code)]
pub fn game_macro(reward_name: &str) -> Option<String> { state().macros.get(reward_name).and_then(Value::as_str).map(str::to_owned) }

/// TS `loadChannelPointConfigs`
pub async fn load_configs() {
    let configured = tokio::task::spawn_blocking(|| config::load(&config::directory())).await.unwrap_or_default();
    log::regular(&summary("loaded channel point configs", configured.values().map(|point| point["label"].as_str().unwrap_or_default())));
    state().configured = configured;
}

fn summary<'a>(prefix: &str, names: impl Iterator<Item = &'a str>) -> String {
    let names: Vec<&str> = names.filter(|name| !name.is_empty()).collect();
    let count = names.len();
    format!("{prefix}: {count}{}", if names.is_empty() { String::new() } else { format!(" ({})", names.join(", ")) })
}

/// TS `getConfiguredChannelPoints`: loads the files first when nothing is loaded.
pub async fn configured() -> Vec<Value> {
    if state().configured.is_empty() { load_configs().await; }
    state().configured.values().cloned().collect()
}

pub async fn configured_by_label(label: &str) -> Option<Value> {
    if state().configured.is_empty() { load_configs().await; }
    state().configured.get(label).cloned()
}

/// TS `isChannelPointPresent`
pub async fn is_present(name: &str) -> bool {
    let name = name.trim().to_owned();
    if name.is_empty() { return false; }
    if state().configured.is_empty() { load_configs().await; }
    if state().configured.contains_key(&name) { return true; }
    tokio::task::spawn_blocking(move || config::read(&config::directory(), &name).is_ok()).await.unwrap_or(false)
}

/// TS `emitChannelPointConfigUpdate`
fn notify_update() {
    registry::notify("notify_channel_point_update", update_payload());
}

pub(super) fn clear_runtime() {
    {
        let mut state = state();
        state.rewards.clear();
        state.active.clear();
        state.all.clear();
        state.macros.clear();
    }
    notify_update();
}

// --- Twitch rewards (Helix channel_points/custom_rewards) -----------------------------------------

fn title_of(reward: &Value) -> &str { reward["title"].as_str().unwrap_or_default() }

/// TS `fetchChannelPointData`
async fn fetch_rewards(client: &TwitchClient, channel: &str) -> Result<()> {
    let answer = client.helix(Method::GET, "channel_points/custom_rewards", &[("broadcaster_id", channel), ("only_manageable_rewards", "false")], None).await?;
    let mut rewards: Vec<(String, Value)> = Vec::new();
    for reward in answer["data"].as_array().cloned().unwrap_or_default() {
        let title = title_of(&reward).to_owned();
        match rewards.iter_mut().find(|(existing, _)| *existing == title) { Some(entry) => entry.1 = reward, None => rewards.push((title, reward)) }
    }
    log::regular(&summary("detected twitch channel points", rewards.iter().map(|(title, _)| title.as_str())));
    state().rewards = rewards;
    Ok(())
}

fn remember_reward(reward: Value) {
    let title = title_of(&reward).to_owned();
    let mut state = state();
    match state.rewards.iter_mut().find(|(existing, _)| *existing == title) { Some(entry) => entry.1 = reward, None => state.rewards.push((title, reward)) }
}

fn rewards() -> Vec<Value> { state().rewards.iter().map(|(_, reward)| reward.clone()).collect() }

/// TS `findTwitchChannelPointForConfig`
fn reward_for(config: &Value) -> Option<Value> {
    let state = state();
    let by_title = |key: &str| config[key].as_str().and_then(|title| state.rewards.iter().find(|(existing, _)| existing == title)).map(|(_, reward)| reward.clone());
    by_title("label").or_else(|| by_title("name")).or_else(|| {
        let (label, name) = (config["label"].as_str().map(config::lookup), config["name"].as_str().map(config::lookup));
        state.rewards.iter().map(|(_, reward)| reward).find(|reward| { let title = config::lookup(title_of(reward)); Some(&title) == label.as_ref() || Some(&title) == name.as_ref() }).cloned()
    })
}

async fn patch_reward(client: &TwitchClient, channel: &str, id: &str, body: Value) -> Result<()> {
    client.helix(Method::PATCH, "channel_points/custom_rewards", &[("broadcaster_id", channel), ("id", id)], Some(body)).await.map(|_| ())
}

/// TS `createMissingTwitchChannelPoint`: a reward from the local metadata, `None` when Twitch refuses.
async fn create_missing(client: &TwitchClient, channel: &str, config: &Value) -> Option<Value> {
    let title = text(first(config, &["label", "name"]));
    if title.is_empty() { return None; }
    let cost = crate::twitch::moderation::number(&config["cost"]).filter(|cost| *cost != 0.0).unwrap_or(1.0).max(1.0).floor() as i64;
    let (enabled, input, auto) = (config::coerce_boolean(config.get("enable_default")), config::coerce_boolean(config.get("input_required")), config::coerce_boolean(config.get("auto_accept")));
    log::regular(&format!("create twitch channel point {title} (cost={cost}, enabled={}, input={})", if enabled { "yes" } else { "no" }, if input { "yes" } else { "no" }));
    let body = json!({"title": title, "cost": cost, "is_enabled": enabled, "is_user_input_required": input, "should_redemptions_skip_request_queue": auto});
    match client.helix(Method::POST, "channel_points/custom_rewards", &[("broadcaster_id", channel)], Some(body)).await {
        Ok(answer) => { let reward = answer["data"][0].clone(); remember_reward(reward.clone()); Some(reward) }
        Err(error) => { log::warn(&format!("create twitch channel point {title} failed:")); log::warn(&format!("{error:#}")); None }
    }
}

/// TS `syncChannelPointTwitchSettings`: input and auto accept follow the config.
async fn sync_settings(client: &TwitchClient, channel: &str, config: &Value, reward: &Value) {
    let (input, auto) = (config::coerce_boolean(config.get("input_required")), config::coerce_boolean(config.get("auto_accept")));
    if (reward["is_user_input_required"] == json!(true)) == input && (reward["should_redemptions_skip_request_queue"] == json!(true)) == auto { return; }
    let title = title_of(reward).to_owned();
    log::regular(&format!("update channel point settings {title}: input={input}, auto_accept={auto}"));
    match patch_reward(client, channel, reward["id"].as_str().unwrap_or_default(), json!({"is_user_input_required": input, "should_redemptions_skip_request_queue": auto})).await {
        Ok(()) => {
            let mut state = state();
            if let Some((_, local)) = state.rewards.iter_mut().find(|(existing, _)| *existing == title) {
                local["is_user_input_required"] = json!(input);
                local["should_redemptions_skip_request_queue"] = json!(auto);
            }
        }
        Err(error) => { log::warn(&format!("update channel point settings {title} failed:")); log::warn(&format!("{error:#}")); }
    }
}

/// TS `enableChannelPoint`
async fn set_enabled(client: &TwitchClient, channel: &str, reward: &Value, enable: bool) {
    if reward["is_enabled"] == json!(enable) { return; }
    let verb = if enable { "enable" } else { "disable" };
    log::regular(&format!("{verb} channel point {}", title_of(reward)));
    if let Err(error) = patch_reward(client, channel, reward["id"].as_str().unwrap_or_default(), json!({"is_paused": false, "is_enabled": enable})).await {
        log::warn(&format!("{verb} channel point {} failed:", title_of(reward)));
        log::warn(&format!("{error:#}"));
    }
}

/// TS `createChannelPointPayload`: what the panel shows for one point.
fn payload(configured: &Value, reward: Option<&Value>, active: bool) -> Value {
    let twitch_title = reward.and_then(|reward| reward["title"].as_str());
    let pick = |keys: &[&str]| first(configured, keys).map(|value| crate::macros::template::to_js_string(value));
    let label = pick(&["label", "name"]).or(twitch_title.map(str::to_owned)).unwrap_or_default();
    let name = pick(&["name", "label"]).or(twitch_title.map(str::to_owned)).unwrap_or_else(|| label.clone());
    let twitch_input = reward.is_some_and(|reward| reward["is_user_input_required"] == json!(true));
    let mut result = configured.as_object().cloned().unwrap_or_default();
    let mut set = |key: &str, value: Value| { result.insert(key.to_owned(), value); };
    set("name", json!(name));
    set("label", json!(label));
    set("twitch_label", json!(twitch_title.map(str::to_owned).or_else(|| pick(&["twitch_label"])).unwrap_or_else(|| label.clone())));
    set("twitch_name", json!(twitch_title.map(str::to_owned).or_else(|| pick(&["twitch_name"])).unwrap_or_else(|| name.clone())));
    set("id", json!(reward.and_then(|reward| reward["id"].as_str().map(str::to_owned)).or_else(|| pick(&["id"])).unwrap_or_default()));
    set("background", json!(reward.and_then(|reward| reward["background_color"].as_str().map(str::to_owned)).or_else(|| pick(&["background"])).unwrap_or_default()));
    set("image", json!(reward_image(reward).or_else(|| pick(&["image"]).filter(|image| !image.is_empty())).unwrap_or_default()));
    set("active", json!(active));
    set("exists_on_twitch", json!(reward.is_some()));
    set("input_required", json!(config::coerce_boolean(configured.get("input_required")) || twitch_input));
    set("twitch_input_required", json!(twitch_input));
    set("twitch_enabled", json!(reward.is_some_and(|reward| reward["is_enabled"] == json!(true))));
    set("twitch_paused", json!(reward.is_some_and(|reward| reward["is_paused"] == json!(true))));
    Value::Object(result)
}

/// Twurple `getImageUrl(4)`: the custom image, else the default one.
fn reward_image(reward: Option<&Value>) -> Option<String> {
    let reward = reward?;
    ["image", "default_image"].iter().find_map(|key| reward[*key]["url_4x"].as_str().filter(|url| !url.is_empty()).map(str::to_owned))
}

/// TS `pushUniqueChannelPoint`
fn push_unique(target: &mut Vec<Value>, used: &mut HashSet<String>, payload: Value) {
    let key = match payload["id"].as_str().filter(|id| !id.is_empty()) {
        Some(id) => format!("id:{id}"),
        None => format!("name:{}", config::key(&text(first(&payload, &["label", "name"])))),
    };
    if used.insert(key) { target.push(payload); }
}

/// Names from the category's selector lists (`- Name` or `- name: Name`).
fn selector_names(list: Option<&Value>) -> Vec<String> {
    list.and_then(Value::as_array).into_iter().flatten()
        .filter_map(|point| match point { Value::String(name) => Some(name.clone()), other => first(other, &["name", "label"]).and_then(Value::as_str).map(str::to_owned) })
        .map(|name| name.trim().to_owned()).filter(|name| !name.is_empty()).collect()
}

/// TS `updateChannelPoints`: reads the rewards from Twitch, creates the missing ones, enables what should be
/// enabled and rebuilds what the panel shows.
pub async fn update() -> Result<()> {
    let client = client().context("twitch is not connected")?;
    let channel = client.primary_channel_id().context("twitch is not connected")?.to_owned();
    fetch_rewards(&client, &channel).await?;

    let library = crate::config::settings::section("category_library");
    let game = if library["enabled"] == json!(true) && library["apply_channel_points"] == json!(true) { crate::category::active_entry().unwrap_or(Value::Null) } else { Value::Null };
    let configured_points = configured().await;
    log::regular(&summary("detected local channel point configs", configured_points.iter().map(|point| point["label"].as_str().unwrap_or_default())));

    let selected = selector_names(game.get("channel_points"));
    log::regular(&summary("game channel point selectors", selected.iter().map(String::as_str)));
    let selected: HashSet<String> = selected.iter().map(|name| config::lookup(name)).collect();
    let blocked_names = selector_names(game.get("blocked_channel_points"));
    log::regular(&summary("blocked channel points", blocked_names.iter().map(String::as_str)));
    let blocked: HashSet<String> = blocked_names.iter().map(|name| config::lookup(name)).collect();

    // Enabled by `enable_default` or the category; a blocked point is never enabled.
    let desired_names: Vec<String> = configured_points.iter().filter_map(|point| {
        let name = first(point, &["label", "name"]).and_then(Value::as_str).filter(|name| !name.trim().is_empty())?;
        let normalized = config::lookup(name);
        (!blocked.contains(&normalized) && (point["enable_default"] == json!(true) || selected.contains(&normalized))).then(|| name.to_owned())
    }).collect();
    log::regular(&summary("desired enabled channel points", desired_names.iter().map(String::as_str)));
    let desired: HashSet<String> = desired_names.iter().map(|name| config::lookup(name)).collect();

    let macros: Map<String, Value> = configured_points.iter().filter_map(|point| {
        let label = first(point, &["label", "name"]).and_then(Value::as_str)?;
        let macro_name = point["macro"].as_str().map(str::trim).filter(|name| !name.is_empty())?;
        Some((label.to_owned(), json!(macro_name)))
    }).collect();
    state().macros = macros;

    let existing = rewards();
    let (to_enable, to_disable): (Vec<&Value>, Vec<&Value>) = existing.iter().partition(|reward| desired.contains(&config::lookup(title_of(reward))));
    log::regular(&summary("twitch channel points to enable", to_enable.iter().map(|reward| title_of(reward))));
    log::regular(&summary("twitch channel points to disable", to_disable.iter().map(|reward| title_of(reward))));
    for reward in to_disable { set_enabled(&client, &channel, reward, false).await; }
    for reward in to_enable { set_enabled(&client, &channel, reward, true).await; }

    let (mut active, mut all) = (Vec::new(), Vec::new());
    let (mut active_keys, mut all_keys) = (HashSet::new(), HashSet::new());
    for point in &configured_points {
        let Some(label) = first(point, &["label", "name"]).and_then(Value::as_str).filter(|label| !label.is_empty()) else { continue };
        let is_blocked = blocked.contains(&config::lookup(label));
        let mut reward = reward_for(point);
        log::regular(&format!("match configured channel point {label}: {}", match &reward { Some(reward) => format!("twitch={} ({})", title_of(reward), reward["id"].as_str().unwrap_or_default()), None => "missing on twitch".into() }));
        if reward.is_none() {
            reward = create_missing(&client, &channel, point).await;
            // Creation follows `enable_default`: a point the category blocks is switched off at once.
            if let (Some(created), true) = (&reward, is_blocked) { set_enabled(&client, &channel, created, false).await; }
        }
        if let Some(reward) = &reward { sync_settings(&client, &channel, point, reward).await; }
        // The settings sync may have changed the stored reward.
        let reward = reward.as_ref().and_then(|reward| rewards().into_iter().find(|current| current["id"] == reward["id"]));
        let is_active = !is_blocked && reward.as_ref().is_some_and(|reward| desired.contains(&config::lookup(title_of(reward))));
        let mut configured = point.clone();
        configured["blocked"] = json!(is_blocked);
        let entry = payload(&configured, reward.as_ref(), is_active);
        push_unique(&mut all, &mut all_keys, entry.clone());
        if reward.is_some() && is_active { push_unique(&mut active, &mut active_keys, entry); }
    }
    // Twitch rewards without a config stay visible in the panel.
    for reward in rewards() {
        let title = config::lookup(title_of(&reward));
        let is_blocked = blocked.contains(&title);
        let is_active = !is_blocked && desired.contains(&title);
        let entry = payload(&json!({"blocked": is_blocked}), Some(&reward), is_active);
        push_unique(&mut all, &mut all_keys, entry.clone());
        if is_active { push_unique(&mut active, &mut active_keys, entry); }
    }
    log::regular(&format!("channel point update complete: active={}, all={}, macros={}", active.len(), all.len(), state().macros.len()));
    { let mut state = state(); state.active = active; state.all = all; }
    notify_update();
    Ok(())
}

/// TS `ChannelPointsEvent.syncChannelPointRewards`: at startup rewards missing on Twitch are created from the
/// configs (with the fallback cost), then everything is brought in line.
pub async fn sync() {
    let result: Result<()> = async {
        let client = client().context("twitch is not connected")?;
        let channel = client.primary_channel_id().context("twitch is not connected")?.to_owned();
        let answer = client.helix(Method::GET, "channel_points/custom_rewards", &[("broadcaster_id", &channel), ("only_manageable_rewards", "false")], None).await?;
        let titles: Vec<String> = answer["data"].as_array().into_iter().flatten().map(|reward| title_of(reward).to_owned()).collect();
        for point in configured().await {
            let label = point["label"].as_str().unwrap_or_default();
            if titles.iter().any(|title| title == label) { continue; }
            log::notice(&format!("create config channel point: {label}"));
            let cost = point["cost"].as_f64().filter(|_| point["cost"].is_number()).unwrap_or(992.0);
            let body = json!({"title": label, "cost": cost as i64, "is_user_input_required": point["input_required"] == json!(true), "should_redemptions_skip_request_queue": point["auto_accept"] == json!(true)});
            client.helix(Method::POST, "channel_points/custom_rewards", &[("broadcaster_id", &channel)], Some(body)).await?;
        }
        update().await
    }.await;
    if let Err(error) = result { log::warn("failed to sync channel point rewards"); log::warn(&format!("{error:#}")); }
}

/// TS `updateActiveChannelPoint`: a reward was switched on or off on Twitch.
pub fn set_active(id: &str, is_active: bool) {
    {
        let mut state = state();
        if !state.active.iter().any(|reward| reward["id"] == id) { return; }
        mark(&mut state, id, is_active);
    }
    notify_update();
}

/// Sets `active` of every panel entry of a reward.
fn mark(state: &mut State, id: &str, active: bool) {
    let State { active: shown, all, .. } = state;
    for entry in shown.iter_mut().chain(all.iter_mut()).filter(|entry| entry["id"] == id) { entry["active"] = json!(active); }
}

/// The reward of a configured point (by `name`, then `label`).
fn reward_by_name(point: &Value) -> Option<Value> {
    let state = state();
    ["name", "label"].iter().find_map(|key| point[*key].as_str().and_then(|title| state.rewards.iter().find(|(existing, _)| existing == title))).map(|(_, reward)| reward.clone())
}

async fn switch(point: &Value, body: Value, active: bool) -> Result<bool> {
    let Some(reward) = reward_by_name(point) else { return Ok(false) };
    let client = client().context("twitch is not connected")?;
    let channel = client.primary_channel_id().context("twitch is not connected")?.to_owned();
    let id = reward["id"].as_str().unwrap_or_default().to_owned();
    patch_reward(&client, &channel, &id, body).await?;
    mark(&mut state(), &id, active);
    notify_update();
    Ok(true)
}

/// TS `toggleChannelPointPause`
pub async fn toggle_pause(point: &Value, pause: bool) -> Result<bool> { switch(point, json!({"is_paused": pause}), !pause).await }

/// TS `toggleChannelPoint`
pub async fn toggle(point: &Value, enable: bool) -> Result<bool> { switch(point, json!({"is_paused": false, "is_enabled": enable}), enable).await }

/// Panel edit of a file: the file operations around a reload (TS `setReloadUpdate(false)` ... `(true)`).
async fn changing<T>(action: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    registry::notify("notify_reload_update", json!({"finished": false}));
    let result = action.await;
    registry::notify("notify_reload_update", json!({"finished": true}));
    result
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work).await.map_err(|error| anyhow::anyhow!("file task failed: {error}"))?
}

pub async fn edit(input: &str, content: &str, patch: Map<String, Value>) -> Result<Value> {
    changing(async {
        let (input, content) = (input.to_owned(), content.to_owned());
        let result = blocking(move || config::edit(&config::directory(), &input, &content, &patch)).await?;
        load_configs().await;
        update().await?;
        Ok(result)
    }).await
}

pub async fn delete(input: &str) -> Result<Value> {
    changing(async {
        let input = input.to_owned();
        let (path, label) = { let input = input.clone(); blocking(move || Ok(config::label_of(&config::directory(), &input))).await? };
        let reward = reward_for(&json!({"label": label, "name": label}));
        if let (Some(reward), Some(client)) = (&reward, client()) {
            log::regular(&format!("delete twitch channel point {}", title_of(reward)));
            let channel = client.primary_channel_id().unwrap_or_default().to_owned();
            if let Err(error) = client.helix(Method::DELETE, "channel_points/custom_rewards", &[("broadcaster_id", &channel), ("id", reward["id"].as_str().unwrap_or_default())], None).await {
                log::warn(&format!("delete twitch channel point {} failed:", title_of(reward)));
                log::warn(&format!("{error:#}"));
            }
        }
        let mut result = blocking(move || Ok(config::remove(&config::directory(), path.as_deref(), &input))).await?;
        load_configs().await;
        update().await?;
        result["deleted"] = json!(true);
        result["deleted_from_twitch"] = json!(reward.is_some());
        Ok(result)
    }).await
}

pub async fn move_file(source: &str, target: &str) -> Result<Value> {
    let (source, target) = (source.to_owned(), target.to_owned());
    let result = blocking(move || config::rename(&config::directory(), &source, &target)).await?;
    load_configs().await;
    notify_update();
    Ok(result)
}

pub async fn upload(files: Vec<(String, Vec<u8>)>) -> Result<Vec<String>> {
    changing(async {
        let added = blocking(move || config::upload(&config::directory(), files)).await?;
        load_configs().await;
        update().await?;
        Ok(added)
    }).await
}

pub async fn list() -> Result<Value> {
    let files = blocking(|| Ok(config::list(&config::directory()))).await?;
    Ok(json!({"files": files, "channel_points": configured().await}))
}

pub async fn read(input: &str) -> Result<Value> {
    let input = input.to_owned();
    blocking(move || config::read(&config::directory(), &input)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_panel_payload_merges_config_and_twitch() {
        let configured = json!({"label": "Hug", "name": "Hug", "macro": "m", "input_required": false, "blocked": false, "cost": 100});
        let reward = json!({"id": "r1", "title": "Hug", "background_color": "#fff", "is_enabled": true, "is_paused": false, "is_user_input_required": true,
            "image": null, "default_image": {"url_4x": "https://img/4x.png"}});
        let entry = payload(&configured, Some(&reward), true);
        assert_eq!((&entry["id"], &entry["background"], &entry["image"], &entry["active"], &entry["exists_on_twitch"]), (&json!("r1"), &json!("#fff"), &json!("https://img/4x.png"), &json!(true), &json!(true)));
        assert_eq!((&entry["input_required"], &entry["twitch_input_required"], &entry["twitch_enabled"], &entry["twitch_paused"], &entry["cost"]), (&json!(true), &json!(true), &json!(true), &json!(false), &json!(100)));
        assert_eq!(entry["twitch_label"], "Hug");

        let missing = payload(&configured, None, false);
        assert_eq!((&missing["id"], &missing["twitch_label"], &missing["exists_on_twitch"], &missing["image"], &missing["twitch_enabled"]), (&json!(""), &json!("Hug"), &json!(false), &json!(""), &json!(false)));
        let only_twitch = payload(&json!({"blocked": true}), Some(&reward), false);
        assert_eq!((&only_twitch["label"], &only_twitch["name"], &only_twitch["blocked"]), (&json!("Hug"), &json!("Hug"), &json!(true)));
    }

    #[test]
    fn entries_are_unique_by_id_or_name() {
        let (mut list, mut used) = (Vec::new(), HashSet::new());
        for entry in [json!({"id": "1", "label": "A"}), json!({"id": "1", "label": "B"}), json!({"id": "", "label": "New Point"}), json!({"id": "", "name": "new point"})] {
            push_unique(&mut list, &mut used, entry);
        }
        assert_eq!(list.len(), 2);
    }

    #[test]
    fn category_selectors_accept_names_and_objects() {
        let list = json!(["Wunsch", {"name": " Fail "}, {"label": "Other"}, {"x": 1}, "  ", 5]);
        assert_eq!(selector_names(Some(&list)), ["Wunsch", "Fail", "Other"]);
        assert!(selector_names(None).is_empty());
    }

    #[test]
    fn marking_changes_every_entry_of_a_reward() {
        let mut state = State { active: vec![json!({"id": "1", "active": true})], all: vec![json!({"id": "1", "active": true}), json!({"id": "2", "active": true})], ..Default::default() };
        mark(&mut state, "1", false);
        assert_eq!((&state.active[0]["active"], &state.all[0]["active"], &state.all[1]["active"]), (&json!(false), &json!(false), &json!(true)));
    }
}
