//! Panel APIs (TS api/ChannelPoints/*, clients/webserver/api/ChannelPoints) and the `channel_point` macro channel.
use super::{is_present, toggle, toggle_pause};
use crate::{abstracts::{api::{api_error, Api, ApiFuture, FnApi, UploadedFile}, macro_task::{MacroTask, TaskFuture, Variables}},
    internal::log, macros::template::to_js_string, server::apis::register, twitch::{client, moderation::{first, text}}};
use anyhow::Result;
use serde_json::{json, Map, Value};

/// `data.path ?? data.file ?? data.name`
fn path_of(data: &Value) -> String { first(data, &["path", "file", "name"]).map(to_js_string).unwrap_or_default() }

/// `{status: "okay", ...result}` or `{error}`.
fn okay(result: Result<Value>) -> Value {
    match result {
        Ok(Value::Object(fields)) => { let mut response = Map::from_iter([("status".to_owned(), json!("okay"))]); response.extend(fields); Value::Object(response) }
        Ok(other) => json!({"status": "okay", "result": other}),
        Err(error) => api_error(format!("{error:#}")),
    }
}

/// The fields the panel may change while it edits a file.
fn patch_of(data: &Value) -> Map<String, Value> {
    let point = first(data, &["channel_point", "channelPoint"]).cloned().unwrap_or_else(|| json!({}));
    let pick = |keys: &[&str], fallback: &str| first(data, keys).or_else(|| point.get(fallback).filter(|value| !value.is_null())).cloned();
    let mut patch = Map::new();
    for (key, value) in [
        ("label", pick(&["label"], "label")),
        ("name", first(data, &["configName", "channelPointName", "name"]).cloned().or_else(|| first(&point, &["name", "label"]).cloned())),
        ("asset", pick(&["asset"], "asset")), ("macro", pick(&["macro"], "macro")), ("cost", pick(&["cost"], "cost")),
        ("enable_default", pick(&["enable_default"], "enable_default")), ("auto_accept", pick(&["auto_accept"], "auto_accept")),
        ("strip_emotes", pick(&["strip_emotes"], "strip_emotes")), ("strip_urls", pick(&["strip_urls"], "strip_urls")), ("input_required", pick(&["input_required"], "input_required")),
    ] {
        if let Some(value) = value { patch.insert(key.into(), value); }
    }
    patch
}

/// `channel_points/upload`: a multipart POST.
struct UploadApi;

impl Api for UploadApi {
    fn rest_endpoint(&self) -> Option<&str> { Some("channel_points/upload") }
    fn rest_post(&self) -> bool { true }
    fn handle(&self, _data: Value) -> ApiFuture<'_> { Box::pin(async { api_error("expected multipart/form-data") }) }
    fn handle_upload(&self, _data: Value, files: Vec<UploadedFile>) -> ApiFuture<'_> {
        Box::pin(async move {
            let files = files.into_iter().map(|file| (file.file_name.unwrap_or_else(|| "channel_point.yaml".into()), file.data)).collect();
            match super::upload(files).await {
                Ok(added) => json!({"status": "okay", "added": added}),
                Err(error) => json!({"error": true, "message": format!("{error:#}")}),
            }
        })
    }
}

pub fn register_apis() -> Result<(), String> {
    // New panels get the (still empty) state until the first update (TS `getChannelPointUpdatePayload`).
    super::notify_update();
    register(FnApi::post("channel_points/list", "channel_points_list", |_| async move { match super::list().await { Ok(list) => list, Err(error) => api_error(format!("{error:#}")) } }))?;
    register(FnApi::post("channel_points/read", "channel_points_read", |data| async move { okay(super::read(&path_of(&data)).await) }))?;
    register(FnApi::post("channel_points/edit", "channel_points_edit", |data| async move {
        let content = first(&data, &["content"]).map(to_js_string).unwrap_or_default();
        okay(super::edit(&path_of(&data), &content, patch_of(&data)).await)
    }))?;
    // TS did not await the delete, so its answer only said "okay"; the result fields are added here.
    register(FnApi::post("channel_points/delete", "channel_points_delete", |data| async move { okay(super::delete(&path_of(&data)).await) }))?;
    register(FnApi::post("channel_points/move", "channel_points_move", |data| async move {
        let pick = |key: &str| data.get(key).filter(|value| !value.is_null()).map(to_js_string).unwrap_or_default();
        okay(super::move_file(&pick("source"), &pick("target")).await)
    }))?;
    register(FnApi::post("channel_points/exists", "channel_points_exists", |data| async move {
        let name = text(data.get("name"));
        if name.is_empty() { return api_error("channel point name is required"); }
        json!({"name": name, "exists": is_present(&name).await})
    }))?;
    register(FnApi::get("channel_points/get", "channel_points", |_| async move { Value::Array(super::active()) }))?;
    register(FnApi::post("channel_points/toggle", "toggle_channel_point", |data| async move {
        let Some(state) = data.get("state").filter(|state| crate::twitch::commands::params::js_truthy(state)) else { return api_error("missing state") };
        let point = data.get("channel_point").filter(|point| point.get("name").is_some_and(crate::twitch::commands::params::js_truthy));
        let Some(point) = point else { return api_error("missing channel point") };
        // `enable` passes false and `disable` true: this is what TS did, and the panel is written against it.
        let result = match state.as_str().unwrap_or_default() {
            "enable" | "true" => toggle(point, false).await,
            "disable" | "false" => toggle(point, true).await,
            "toggle" => toggle(point, !crate::twitch::commands::params::js_truthy(&point["active"])).await,
            _ => return api_error("invalid state"),
        };
        if let Err(error) = result { return api_error(format!("{error:#}")); }
        json!({})
    }))?;
    crate::server::apis::register(UploadApi)
}

/// TS `ChannelPointMacroTask`
pub struct ChannelPointMacroTask;

pub fn register_task() { crate::macros::register_task(ChannelPointMacroTask); }

/// `pause === true || pause === "true" || ...`
fn is_one_of(value: &Value, words: &[&str]) -> bool { value == &json!(true) || value.as_str().is_some_and(|word| words.contains(&word)) }

impl MacroTask for ChannelPointMacroTask {
    fn channel(&self) -> &'static str { "channel_point" }

    fn handle<'a>(&'a self, method: &'a str, data: Value, variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            let variables = variables.to_value();
            let event = variables.get("event").cloned().unwrap_or(Value::Null);
            let named = first(&data, &["name", "label", "channel_point", "channelPoint"]).cloned()
                .or_else(|| first(&variables["channelPoint"], &["title", "name"]).cloned()).or_else(|| event.get("rewardTitle").filter(|title| !title.is_null()).cloned());
            let name = named.clone().unwrap_or(Value::Null);
            let point = json!({"name": name, "label": name});
            let has_name = named.as_ref().is_some_and(crate::twitch::commands::params::js_truthy);
            // The redemption of the running event (`eventData` or `event`).
            let redemption = first(&variables, &["eventData", "event"]).cloned().unwrap_or(Value::Null);
            let outcome: Result<()> = async {
                match method {
                    "cancel" | "accept" => {
                        let (broadcaster, reward, id) = (text(redemption.get("broadcasterId")), text(redemption.get("rewardId")), text(redemption.get("id")));
                        if broadcaster.is_empty() || reward.is_empty() || id.is_empty() { log::warn(&format!("channel_point {method} requires broadcasterId, rewardId and redemption id")); return Ok(()); }
                        let status = if method == "cancel" { "CANCELED" } else { "FULFILLED" };
                        if let Some(client) = client() { update_status(&client, &broadcaster, &reward, &id, status).await?; }
                    }
                    "pause" | "unpause" | "toggle_pause" | "enable" | "disable" | "toggle" if !has_name => { log::warn(&format!("channel_point {method} requires name")); }
                    "pause" => { toggle_pause(&point, true).await?; }
                    "unpause" => { toggle_pause(&point, false).await?; }
                    "toggle_pause" => {
                        let pause = first(&data, &["pause", "paused", "state"]);
                        toggle_pause(&point, pause.is_none_or(|pause| is_one_of(pause, &["true", "pause", "paused"]))).await?;
                    }
                    "enable" => { toggle(&point, true).await?; }
                    "disable" => { toggle(&point, false).await?; }
                    "toggle" => match first(&data, &["enable", "enabled", "state"]) {
                        None => log::warn("channel_point toggle requires state, enable or enabled"),
                        Some(state) => { toggle(&point, is_one_of(state, &["true", "enable", "enabled"])).await?; }
                    },
                    other => log::warn(&format!("invalid channel_point method: {other}")),
                }
                Ok(())
            }.await;
            outcome
        })
    }
}

/// Helix `PATCH channel_points/custom_rewards/redemptions`.
pub(crate) async fn update_status(client: &crate::twitch::TwitchClient, broadcaster: &str, reward: &str, id: &str, status: &str) -> Result<()> {
    client.helix(reqwest::Method::PATCH, "channel_points/custom_rewards/redemptions", &[("id", id), ("broadcaster_id", broadcaster), ("reward_id", reward)], Some(json!({"status": status}))).await.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_edit_patch_prefers_the_top_level_fields() {
        let data = json!({"path": "a", "label": "L", "channel_point": {"label": "ignored", "name": "N", "macro": "m", "cost": 5, "auto_accept": null}, "cost": null, "configName": "C"});
        let patch = patch_of(&data);
        assert_eq!(Value::Object(patch), json!({"label": "L", "name": "C", "macro": "m", "cost": 5}), "null falls through like ??, absent stays absent");
    }

    #[test]
    fn words_toggle_by_their_meaning() {
        assert!(is_one_of(&json!(true), &["x"]) && is_one_of(&json!("paused"), &["paused"]) && !is_one_of(&json!("no"), &["paused"]) && !is_one_of(&json!(1), &["paused"]));
    }
}
