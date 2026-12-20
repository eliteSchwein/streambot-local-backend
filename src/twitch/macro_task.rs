//! The `twitch` macro channel (TS `helper/MacroTasks/TwitchMacroTask.ts`).
//!
//! `data` arrives interpolated like in TS; TS filled the templates once more against `data` + the macro
//! variables, which is kept (`text`, `resolve_template_value`). A task that cannot run logs a warning and ends,
//! it never stops the macro.
use super::{commands::params::{js_truthy, number_value}, moderation::{first, number, Context}};
use crate::{abstracts::macro_task::{MacroTask, TaskFuture, Variables}, internal::log, macros::template::{fill, to_js_string}};
use anyhow::{bail, Result};
use reqwest::Method;
use serde_json::{json, Map, Value};
use std::time::{Duration, Instant};

pub struct TwitchMacroTask;

pub fn register_task() { crate::macros::register_task(TwitchMacroTask); }

/// What a method needs from the task data and the template scope.
struct Scope { data: Value, template: Value }

impl Scope {
    fn new(data: Value, variables: &Variables) -> Self {
        let snapshot = variables.snapshot();
        let mut template = data.as_object().cloned().unwrap_or_default();
        template.extend(snapshot.clone());
        template.insert("variables".into(), Value::Object(snapshot));
        Self { data, template: Value::Object(template) }
    }

    fn get(&self, key: &str) -> Option<&Value> { self.data.get(key) }

    /// `fillTemplate(String(value ?? ""), templateData).trim()`
    fn text(&self, value: Option<&Value>) -> String {
        fill(&value.filter(|value| !value.is_null()).map(to_js_string).unwrap_or_default(), &self.template).trim().to_owned()
    }

    fn field(&self, key: &str) -> String { self.text(self.get(key)) }

    /// `number(value, fallback)`: finite or the fallback (`undefined` and NaN both fall back, `null` is 0).
    fn number(&self, value: Option<&Value>, fallback: Option<f64>) -> Option<f64> {
        value.and_then(number).filter(|number| number.is_finite()).or(fallback)
    }

    /// A value that is exactly one `${path}` becomes that value (objects stay objects).
    fn resolve(&self, value: &Value) -> Value {
        let Value::String(text) = value else { return value.clone() };
        let trimmed = text.trim();
        let Some(path) = trimmed.strip_prefix("${").and_then(|rest| rest.strip_suffix('}')).filter(|path| !path.is_empty() && !path.contains('}')) else { return value.clone() };
        let mut resolved = &self.template;
        for part in path.split('.').map(str::trim).filter(|part| !part.is_empty()) {
            match resolved { Value::Object(map) => resolved = map.get(part).unwrap_or(&Value::Null), Value::Array(list) => resolved = part.parse::<usize>().ok().and_then(|index| list.get(index)).unwrap_or(&Value::Null), _ => return value.clone() }
        }
        if resolved.is_null() { value.clone() } else { resolved.clone() }
    }

    /// `choices` / `outcomes`: a list or one entry per line, filled and without empty ones.
    fn lines(&self, key: &str) -> Vec<String> {
        match self.get(key) {
            Some(Value::Array(list)) => list.iter().map(|item| self.text(Some(item))).filter(|text| !text.is_empty()).collect(),
            other => other.filter(|value| !value.is_null()).map(to_js_string).unwrap_or_default().split('\n').map(|line| self.text(Some(&Value::String(line.to_owned())))).filter(|text| !text.is_empty()).collect(),
        }
    }

    /// `data.enabled !== false`
    fn enabled(&self) -> bool { self.get("enabled") != Some(&Value::Bool(false)) }

    /// The id of a user given as login, id or user object (`${user}`); lean: nothing is fetched for an object with an id.
    async fn user_id(&self, context: &Context, value: Option<&Value>) -> Result<Option<String>> {
        let Some(value) = value else { return Ok(None) };
        let value = self.resolve(value);
        if value.is_null() || value == json!("") { return Ok(None); }
        if let Some(id) = value.get("id").filter(|id| js_truthy(id)) { return Ok(Some(to_js_string(id))); }
        Ok(context.resolve_user(&value).await?.and_then(|user| user["id"].as_str().map(str::to_owned)))
    }
}

/// Stores a result under `data.variable` / `data.result_variable` (`a.b.c` creates the objects on the way).
fn store_result(scope: &Scope, variables: &Variables, value: Value) {
    let path = scope.text(first(&scope.data, &["variable", "result_variable"]));
    let parts: Vec<&str> = path.split('.').map(str::trim).filter(|part| !part.is_empty()).collect();
    let Some((last, parents)) = parts.split_last() else { return };
    variables.with(|map| {
        let mut target = map;
        for key in parents {
            let entry = target.entry(key.to_string()).or_insert(Value::Null);
            if !entry.is_object() { *entry = json!({}); }
            let Value::Object(next) = entry else { return };
            target = next;
        }
        target.insert((*last).to_owned(), value);
    });
}

fn settings(pairs: &[(&str, Value)]) -> Map<String, Value> { pairs.iter().map(|(key, value)| ((*key).to_owned(), value.clone())).collect() }

/// `Math.round`
fn round(number: f64) -> i64 { (number + 0.5).floor() as i64 }

/// slow_chat / enable_slow_chat / disable_slow_chat: the settings to send, or why the task stops.
fn slow_chat_settings(scope: &Scope, method: &str) -> Result<Map<String, Value>, &'static str> {
    let enabled = match method { "enable_slow_chat" => true, "disable_slow_chat" => false, _ => scope.enabled() };
    if !enabled { return Ok(settings(&[("slow_mode", json!(false))])); }
    let delay = scope.number(first(&scope.data, &["delay", "duration"]), Some(30.0)).unwrap_or(30.0);
    if !(3.0..=120.0).contains(&delay) { return Err("twitch slow_chat delay must be between 3 and 120 seconds"); }
    Ok(settings(&[("slow_mode", json!(true)), ("slow_mode_wait_time", json!(round(delay)))]))
}

/// The range is checked even when the mode is switched off (TS did).
fn followers_only_settings(scope: &Scope) -> Result<Map<String, Value>, &'static str> {
    let delay = scope.number(first(&scope.data, &["delay", "duration"]), Some(0.0)).unwrap_or(0.0);
    if !(0.0..=129_600.0).contains(&delay) { return Err("twitch followers_only delay must be between 0 and 129600 minutes"); }
    Ok(if scope.enabled() { settings(&[("follower_mode", json!(true)), ("follower_mode_duration", json!(round(delay)))]) } else { settings(&[("follower_mode", json!(false))]) })
}

/// `chat_settings`: any number of settings at once.
fn chat_settings(scope: &Scope) -> Result<Map<String, Value>, &'static str> {
    let present = |key: &str| scope.get(key).is_some();
    let truthy = |value: Option<&Value>| value.is_some_and(js_truthy);
    let mut result = Map::new();

    if present("slow_mode") || present("slow") {
        let enabled = truthy(first(&scope.data, &["slow_mode", "slow"]));
        result.insert("slow_mode".into(), json!(enabled));
        if enabled && (present("slow_delay") || present("delay")) {
            let delay = scope.number(first(&scope.data, &["slow_delay", "delay"]), None);
            let Some(delay) = delay.filter(|delay| (3.0..=120.0).contains(delay)) else { return Err("twitch chat_settings slow_delay must be between 3 and 120 seconds") };
            result.insert("slow_mode_wait_time".into(), json!(round(delay)));
        }
    }
    if present("emote_only") { result.insert("emote_mode".into(), json!(truthy(scope.get("emote_only")))); }
    if present("followers_only") {
        let enabled = truthy(scope.get("followers_only"));
        result.insert("follower_mode".into(), json!(enabled));
        if enabled && present("followers_delay") {
            let delay = scope.number(scope.get("followers_delay"), None);
            let Some(delay) = delay.filter(|delay| (0.0..=129_600.0).contains(delay)) else { return Err("twitch chat_settings followers_delay must be between 0 and 129600 minutes") };
            result.insert("follower_mode_duration".into(), json!(round(delay)));
        }
    }
    if present("subscribers_only") { result.insert("subscriber_mode".into(), json!(truthy(scope.get("subscribers_only")))); }
    if present("unique_chat") { result.insert("unique_chat_mode".into(), json!(truthy(scope.get("unique_chat")))); }
    if let Some(raw) = scope.get("non_moderator_delay") {
        let enabled = !(raw == &json!(false) || raw.is_null() || raw == &json!(0) || raw == &json!("0"));
        result.insert("non_moderator_chat_delay".into(), json!(enabled));
        if enabled {
            let delay = scope.number(Some(raw), None);
            let Some(delay) = delay.filter(|delay| [2.0, 4.0, 6.0].contains(delay)) else { return Err("twitch chat_settings non_moderator_delay must be 2, 4 or 6 seconds, or false to disable") };
            result.insert("non_moderator_chat_delay_duration".into(), json!(delay as i64));
        }
    }
    if result.is_empty() { return Err("twitch chat_settings requires at least one setting"); }
    Ok(result)
}

impl MacroTask for TwitchMacroTask {
    fn channel(&self) -> &'static str { "twitch" }

    fn handle<'a>(&'a self, method: &'a str, data: Value, variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            log::regular(&format!("trigger twitch: {method}"));
            let Ok(context) = super::moderation::context() else {
                log::warn("twitch macro skipped: twitch is not connected");
                return Ok(());
            };
            let scope = Scope::new(data, variables);
            if let Err(error) = run(&context, &scope, variables, method).await {
                log::warn(&format!("twitch macro {method} failed:"));
                log::warn(&format!("{error:#}"));
            }
            Ok(())
        })
    }
}

/// Logs the reason and ends the task (TS `logWarn(...); return`).
macro_rules! stop { ($($message:tt)*) => {{ log::warn(&format!($($message)*)); return Ok(()); }}; }

async fn run(context: &Context, scope: &Scope, variables: &Variables, method: &str) -> Result<()> {
    let channel = context.channel.as_str();
    let helix = |method: Method, path: &'static str, query: Vec<(&'static str, String)>, body: Option<Value>| async move {
        let query: Vec<(&str, &str)> = query.iter().map(|(key, value)| (*key, value.as_str())).collect();
        context.client.helix(method, path, &query, body).await
    };
    match method {
        "disable_random_clip" => super::clips::disable(true),
        "enable_random_clip" => {
            let channel = Some(scope.field("channel")).filter(|channel| !channel.is_empty())
                .or_else(|| context.client.primary_channel().and_then(|user| ["login", "display_name"].iter().find_map(|key| user[*key].as_str().filter(|name| !name.is_empty())).map(str::to_owned)))
                .unwrap_or_default();
            if channel.is_empty() { stop!("twitch enable_random_clip requires a channel"); }
            // Category filter: an explicit game_id, or `same_category` for the category that is streamed now.
            let mut game_id = scope.field("game_id");
            if game_id.is_empty() && scope.get("same_category").is_some_and(|value| value == &json!(true) || value == &json!("true")) {
                game_id = super::data::cached_category().and_then(|category| category["id"].as_str().map(str::to_owned)).unwrap_or_else(|| crate::overlay::theme::current_game_id().to_string()).trim().to_owned();
                if game_id == "0" { game_id.clear(); }
                if game_id.is_empty() { log::warn("twitch enable_random_clip: same_category set, but no current category known"); }
            }
            let flag = |key: &str| scope.get(key) == Some(&json!(true));
            let single = scope.get("playback_mode") == Some(&json!("single"));
            let top = scope.get("mode") == Some(&json!("top"));
            let max_length = scope.number(scope.get("max_length"), Some(60.0)).unwrap_or(60.0).clamp(5.0, 60.0);
            let options = super::clips::Options {
                channel: channel.clone(), single, top,
                volume: scope.number(scope.get("volume"), Some(50.0)).unwrap_or(50.0).clamp(0.0, 100.0), max_length,
                filter_long: flag("filter_long_videos"), show_info: flag("info"), show_timer: flag("show_timer"),
                recent_days: scope.number(scope.get("recent_clips"), Some(0.0)).unwrap_or(0.0).max(0.0), game_id: game_id.clone(),
            };
            // A failing lookup (unknown channel, Twitch error) stores nothing: the macro only logs it, as in TS.
            match super::clips::enable(&context.client, options).await? {
                None => store_result(scope, variables, json!({"found": false, "playback_ms": 0, "game_id": game_id})),
                Some(clip) => {
                    let seconds = 1f64.max(f64::min(clip["duration"].as_f64().filter(|duration| *duration != 0.0).unwrap_or(1.0), max_length));
                    let mut result = clip.as_object().cloned().unwrap_or_default();
                    for (key, value) in [("found", json!(true)), ("playback_seconds", crate::macros::js::number(seconds)), ("playback_ms", crate::macros::js::number((seconds * 1000.0).ceil())),
                        ("channel", json!(channel)), ("playback_mode", json!(if single { "single" } else { "rotate" })), ("selection", json!(if top { "top" } else { "random" }))] {
                        result.insert(key.into(), value);
                    }
                    store_result(scope, variables, Value::Object(result));
                }
            }
        }
        "clip" => clip(context, scope, variables).await?,
        "user_info" => {
            let raw = scope.get("user").map(|user| scope.resolve(user)).unwrap_or(Value::Null);
            let query = if raw.is_object() { super::moderation::text(first(&raw, &["id", "name"])) }
                else { let user = scope.field("user"); user.strip_prefix('@').unwrap_or(&user).to_owned() };
            if query.is_empty() { stop!("twitch user_info requires user"); }
            let info = super::users::get_user_object(&context.client, &query).await?;
            if info.is_none() { log::warn(&format!("twitch user_info: user not found: {query}")); }
            store_result(scope, variables, info.unwrap_or(Value::Null));
        }
        "shoutout" => {
            let Some(user) = scope.user_id(context, scope.get("user")).await? else { stop!("twitch shoutout requires a valid user") };
            helix(Method::POST, "chat/shoutouts", vec![("from_broadcaster_id", channel.into()), ("to_broadcaster_id", user), ("moderator_id", channel.into())], None).await?;
        }
        "set_category" => {
            let name = scope.field("category");
            if name.is_empty() { stop!("twitch set_category requires category"); }
            let Some(category) = context.client.game_by_name(&name).await? else { stop!("twitch category not found: {name}") };
            context.client.update_channel_game(category["id"].as_str().unwrap_or_default()).await?;
        }
        "poll" => {
            if scope.get("action").filter(|action| !action.is_null()).unwrap_or(&json!("create")) == "create" {
                let (title, choices) = (scope.field("title"), scope.lines("choices"));
                if title.is_empty() || choices.len() < 2 { stop!("twitch poll create requires a title and at least two choices"); }
                let points = scope.get("channel_points_voting").filter(|value| js_truthy(value)).map(|_| scope.number(scope.get("points_per_vote"), Some(1.0)).unwrap_or(1.0));
                let body = json!({"broadcaster_id": channel, "title": title, "choices": choices.iter().map(|choice| json!({"title": choice})).collect::<Vec<_>>(),
                    "duration": number_value(scope.number(scope.get("duration"), Some(60.0)).unwrap_or(60.0)),
                    "channel_points_voting_enabled": points.is_some(), "channel_points_per_vote": number_value(points.unwrap_or(0.0))});
                let poll = helix(Method::POST, "polls", vec![], Some(body)).await?["data"][0].clone();
                store_result(scope, variables, poll);
                return Ok(());
            }
            if !scope.get("poll_id").is_some_and(js_truthy) { stop!("twitch poll end requires poll_id"); }
            // TS passed the status text where Twurple wants `showResult`: any text is truthy, so every end was TERMINATED.
            helix(Method::PATCH, "polls", vec![], Some(json!({"broadcaster_id": channel, "id": scope.field("poll_id"), "status": "TERMINATED"}))).await?;
        }
        "prediction" => {
            let action = scope.get("action").filter(|action| !action.is_null()).cloned().unwrap_or(json!("create"));
            if action == "create" {
                let (title, outcomes) = (scope.field("title"), scope.lines("outcomes"));
                if title.is_empty() || outcomes.len() < 2 { stop!("twitch prediction create requires a title and at least two outcomes"); }
                let body = json!({"broadcaster_id": channel, "title": title, "outcomes": outcomes.iter().map(|outcome| json!({"title": outcome})).collect::<Vec<_>>(),
                    "prediction_window": number_value(scope.number(scope.get("duration"), Some(120.0)).unwrap_or(120.0))});
                let prediction = helix(Method::POST, "predictions", vec![], Some(body)).await?["data"][0].clone();
                store_result(scope, variables, prediction);
                return Ok(());
            }
            if !scope.get("prediction_id").is_some_and(js_truthy) { stop!("twitch prediction {} requires prediction_id", to_js_string(&action)); }
            let id = scope.field("prediction_id");
            let status = match action.as_str() {
                Some("lock") => json!({"status": "LOCKED"}),
                Some("cancel") => json!({"status": "CANCELED"}),
                Some("resolve") => {
                    if !scope.get("winning_outcome_id").is_some_and(js_truthy) { stop!("twitch prediction resolve requires winning_outcome_id"); }
                    json!({"status": "RESOLVED", "winning_outcome_id": scope.field("winning_outcome_id")})
                }
                _ => return Ok(()),
            };
            let mut body = json!({"broadcaster_id": channel, "id": id});
            body.as_object_mut().unwrap().extend(status.as_object().cloned().unwrap_or_default());
            helix(Method::PATCH, "predictions", vec![], Some(body)).await?;
        }
        "stream_marker" => {
            let description = scope.field("description");
            let mut body = json!({"user_id": channel});
            if !description.is_empty() { body["description"] = json!(description); }
            helix(Method::POST, "streams/markers", vec![], Some(body)).await?;
        }
        "vip" => {
            let Some(user) = scope.user_id(context, scope.get("user")).await? else { stop!("twitch vip requires a valid user") };
            let remove = scope.get("action").filter(|action| !action.is_null()).unwrap_or(&json!("add")) == "remove";
            context.set_vip(&user, !remove).await?;
        }
        "slow_chat" | "enable_slow_chat" | "disable_slow_chat" => match slow_chat_settings(scope, method) {
            Ok(settings) => { context.chat_settings(settings).await?; }
            Err(message) => stop!("{message}"),
        },
        "clear_chat" => context.clear_chat().await?,
        "emote_only" => { context.chat_settings(settings(&[("emote_mode", json!(scope.enabled()))])).await?; }
        "followers_only" => match followers_only_settings(scope) {
            Ok(settings) => { context.chat_settings(settings).await?; }
            Err(message) => stop!("{message}"),
        },
        "subscribers_only" => { context.chat_settings(settings(&[("subscriber_mode", json!(scope.enabled()))])).await?; }
        "unique_chat" => { context.chat_settings(settings(&[("unique_chat_mode", json!(scope.enabled()))])).await?; }
        "chat_settings" => match chat_settings(scope) {
            Ok(settings) => { let result = context.chat_settings(settings).await?; store_result(scope, variables, result); }
            Err(message) => stop!("{message}"),
        },
        "ban" => {
            let Some(user) = scope.user_id(context, scope.get("user")).await? else { stop!("twitch ban requires a valid user") };
            let reason = scope.field("reason");
            context.ban(&user, None, Some(reason.as_str()).filter(|reason| !reason.is_empty())).await?;
        }
        "timeout" => {
            let Some(user) = scope.user_id(context, scope.get("user")).await? else { stop!("twitch timeout requires a valid user") };
            let duration = scope.number(scope.get("duration"), None).filter(|duration| *duration != 0.0);
            let Some(duration) = duration.filter(|duration| (1.0..=1_209_600.0).contains(duration)) else { stop!("twitch timeout duration must be between 1 and 1209600 seconds") };
            let reason = scope.field("reason");
            context.ban(&user, Some(duration as i64), Some(reason.as_str()).filter(|reason| !reason.is_empty())).await?;
        }
        "ad" => {
            let duration = scope.number(scope.get("duration"), Some(30.0)).unwrap_or(30.0);
            if ![30.0, 60.0, 90.0, 120.0, 150.0, 180.0].contains(&duration) { stop!("twitch ad duration must be 30, 60, 90, 120, 150 or 180 seconds"); }
            helix(Method::POST, "channels/commercial", vec![], Some(json!({"broadcaster_id": channel, "length": duration as i64}))).await?;
        }
        _ => log::warn(&format!("invalid twitch method: {method}")),
    }
    Ok(())
}

/// Creates a clip and waits until Twitch can resolve it (creating is asynchronous).
async fn clip(context: &Context, scope: &Scope, variables: &Variables) -> Result<()> {
    let delay = scope.get("create_after_delay") == Some(&Value::Bool(true));
    let created = context.client.helix(Method::POST, "clips", &[("broadcaster_id", &context.channel), ("has_delay", if delay { "true" } else { "false" })], None).await?;
    let Some(id) = created["data"][0]["id"].as_str().map(str::to_owned) else { bail!("Twitch did not answer a clip id") };

    let wait = scope.number(scope.get("wait_seconds"), Some(60.0)).unwrap_or(60.0).max(0.0);
    let poll = scope.number(scope.get("poll_interval_ms"), Some(2000.0)).unwrap_or(2000.0).clamp(500.0, 5000.0);
    let deadline = Instant::now() + Duration::from_secs_f64(wait);
    let mut found: Option<Value> = None;
    let mut last_error;
    loop {
        match context.client.helix(Method::GET, "clips", &[("id", &id)], None).await {
            Ok(answer) => { last_error = None; found = answer["data"].as_array().and_then(|clips| clips.first()).cloned(); }
            Err(error) => last_error = Some(error),
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if found.is_some() || left.is_zero() { break; }
        tokio::time::sleep(Duration::from_millis(poll as u64).min(left.max(Duration::from_millis(1)))).await;
    }
    let Some(clip) = found else {
        log::warn(&format!("twitch clip creation failed: clip {id} was not published after {}s", number_value(wait)));
        if let Some(error) = last_error { log::warn(&format!("{error:#}")); }
        // An empty url matters: macros branch on it.
        store_result(scope, variables, json!({"id": id, "url": "", "success": false}));
        return Ok(());
    };
    super::clips::upsert(&clip).await;
    store_result(scope, variables, json!({
        "id": clip["id"], "url": clip["url"], "success": true, "embed_url": clip["embed_url"], "title": clip["title"],
        "broadcaster_id": clip["broadcaster_id"], "broadcaster_name": clip["broadcaster_name"], "creator_id": clip["creator_id"], "creator_name": clip["creator_name"],
        "game_id": clip["game_id"], "language": clip["language"], "thumbnail_url": clip["thumbnail_url"], "duration": clip["duration"], "views": clip["view_count"],
        "video_id": clip["video_id"], "vod_offset": clip["vod_offset"], "created_at": clip["created_at"], "is_featured": clip["is_featured"],
    }));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(data: Value, variables: Value) -> (Scope, Variables) {
        let variables = Variables::new(variables.as_object().cloned().unwrap_or_default());
        (Scope::new(data, &variables), variables)
    }

    #[test]
    fn results_are_stored_along_a_path() {
        let (scope, variables) = scope(json!({"variable": " clip.info "}), json!({"clip": "text"}));
        store_result(&scope, &variables, json!(1));
        assert_eq!(variables.get("clip"), Some(json!({"info": 1})), "something that is not an object is replaced");
        let (scope, variables) = scope_with("result_variable", "a");
        store_result(&scope, &variables, json!({"x": 1}));
        assert_eq!(variables.get("a"), Some(json!({"x": 1})));
        let (scope, variables) = scope_with("variable", " . ");
        store_result(&scope, &variables, json!(1));
        assert!(variables.snapshot().is_empty(), "no usable path stores nothing");
    }

    fn scope_with(key: &str, path: &str) -> (Scope, Variables) { scope(json!({key: path}), json!({})) }

    #[test]
    fn a_whole_placeholder_resolves_to_its_value() {
        let (scope, _) = scope(json!({}), json!({"user": {"id": "5"}, "n": 3}));
        assert_eq!(scope.resolve(&json!("${user}")), json!({"id": "5"}));
        assert_eq!(scope.resolve(&json!(" ${user.id} ")), json!("5"));
        assert_eq!(scope.resolve(&json!("${missing}")), json!("${missing}"));
        assert_eq!(scope.resolve(&json!("a ${n}")), json!("a ${n}"));
        assert_eq!(scope.resolve(&json!(4)), json!(4));
    }

    #[test]
    fn lists_come_from_arrays_or_lines() {
        let (scope, _) = scope(json!({"choices": ["a", "", " ${n} "], "outcomes": "x\n\n ${n}\ny"}), json!({"n": 7}));
        assert_eq!(scope.lines("choices"), ["a", "7"]);
        assert_eq!(scope.lines("outcomes"), ["x", "7", "y"]);
        assert!(scope.lines("none").is_empty());
    }

    #[test]
    fn number_falls_back_like_the_ts_helper() {
        let (scope, _) = scope(json!({"a": null, "b": "x", "c": "12"}), json!({}));
        assert_eq!((scope.number(scope.get("a"), Some(60.0)), scope.number(scope.get("b"), Some(60.0)), scope.number(scope.get("c"), Some(60.0)), scope.number(scope.get("zz"), Some(60.0)), scope.number(scope.get("zz"), None)), (Some(0.0), Some(60.0), Some(12.0), Some(60.0), None));
    }

    #[test]
    fn slow_and_followers_follow_the_macro_rules() {
        let slow = |method: &str, data: Value| slow_chat_settings(&scope(data, json!({})).0, method);
        assert_eq!(Value::Object(slow("slow_chat", json!({})).unwrap()), json!({"slow_mode": true, "slow_mode_wait_time": 30}));
        assert_eq!(Value::Object(slow("enable_slow_chat", json!({"enabled": false, "delay": 10.5})).unwrap()), json!({"slow_mode": true, "slow_mode_wait_time": 11}), "enable ignores `enabled`, the delay is rounded");
        assert_eq!(Value::Object(slow("slow_chat", json!({"enabled": false})).unwrap()), json!({"slow_mode": false}));
        assert!(slow("slow_chat", json!({"delay": 2})).is_err());
        assert_eq!(Value::Object(slow("slow_chat", json!({"duration": "x"})).unwrap()), json!({"slow_mode": true, "slow_mode_wait_time": 30}));

        let followers = |data: Value| followers_only_settings(&scope(data, json!({})).0);
        assert_eq!(Value::Object(followers(json!({"delay": 10})).unwrap()), json!({"follower_mode": true, "follower_mode_duration": 10}));
        assert!(followers(json!({"enabled": false, "delay": -1})).is_err(), "checked even when switching off");
    }

    #[test]
    fn chat_settings_collects_what_is_present() {
        let run = |data: Value| chat_settings(&scope(data, json!({})).0).map(Value::Object);
        assert_eq!(run(json!({"slow": true, "delay": 5, "emote_only": 0, "followers_only": "yes", "followers_delay": 0, "subscribers_only": true, "unique_chat": false, "non_moderator_delay": 4})).unwrap(),
            json!({"slow_mode": true, "slow_mode_wait_time": 5, "emote_mode": false, "follower_mode": true, "follower_mode_duration": 0, "subscriber_mode": true, "unique_chat_mode": false, "non_moderator_chat_delay": true, "non_moderator_chat_delay_duration": 4}));
        assert_eq!(run(json!({"non_moderator_delay": false})).unwrap(), json!({"non_moderator_chat_delay": false}));
        assert_eq!(run(json!({"non_moderator_delay": "0"})).unwrap(), json!({"non_moderator_chat_delay": false}));
        assert!(run(json!({"non_moderator_delay": 3})).is_err() && run(json!({"slow_mode": true, "slow_delay": 1})).is_err() && run(json!({"followers_only": true, "followers_delay": "x"})).is_err());
        assert_eq!(run(json!({"slow_mode": false, "slow_delay": 1})).unwrap(), json!({"slow_mode": false}));
        assert_eq!(run(json!({})).unwrap_err(), "twitch chat_settings requires at least one setting");
    }

    #[test]
    fn javascript_rounding() {
        assert_eq!((round(2.5), round(2.4), round(0.0)), (3, 2, 0));
    }
}
