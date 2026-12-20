//! Commands that are part of the bot itself (TS commands/*Command.ts on top of BaseCommand).
use super::{params::{self, Kind, Param, UserParam}, state, Command, Context, Run};
use crate::{internal::log, locale::translate, twitch::{client, message_links, permissions, shield, sub_months, users}};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};
use std::sync::Arc;

pub const OVERVIEW: &str = "commands";

type Handler = fn(Map<String, Value>, Context) -> BoxFuture<'static, ()>;

/// TS `BaseCommand` fields; the defaults are its defaults (global 5 s, per user 10 s).
struct Spec {
    name: &'static str,
    params: Vec<Param>,
    requires_mod: bool,
    enforce_same: bool,
    handler: Handler,
}

impl Spec {
    fn new(name: &'static str, handler: Handler) -> Self { Self { name, params: Vec::new(), requires_mod: false, enforce_same: false, handler } }
    fn params(mut self, params: Vec<Param>) -> Self { self.params = params; self }
    /// `enforceSame` alone: only the primary channel, anyone may use it.
    fn primary_channel_only(mut self) -> Self { self.enforce_same = true; self }
    fn moderators_only(mut self) -> Self { self.requires_mod = true; self.enforce_same = true; self }

    fn build(self) -> Command {
        let name = self.name;
        let spec = Arc::new(self);
        let run: Run = Arc::new(move |raw, context| { let spec = spec.clone(); Box::pin(async move { spec.run(raw, context).await }) });
        Command::new(name, Vec::new(), 10.0, 5.0, run)
    }

    /// TS `BaseCommand.handleCommand`.
    async fn run(&self, raw: Vec<String>, context: Context) {
        if self.enforce_same && client().and_then(|client| client.primary_channel_id().map(str::to_owned)).as_deref() != Some(context.broadcaster_id.as_str()) { return; }
        if self.requires_mod && !permissions::has_moderator(&context.broadcaster_name, &context.user_id) && !context.is_broadcaster() {
            log::warn(&format!("permission denied: {} in {}", context.user_name, context.broadcaster_name));
            if state::show_error_message() { context.reply(&translate("commands.permission_denied", &[])).await; }
            return;
        }
        if shield::is_active() && !permissions::has_moderator(&context.broadcaster_name, &context.user_id) && !context.is_broadcaster() {
            context.reply(&translate("commands.shield_active", &[])).await;
            return;
        }
        let parsed = match params::parse(&raw, &self.params, UserParam::Light, false).await {
            Ok(parsed) => parsed,
            Err(error) => { params::reply_error(&context, self.name, &raw, &self.params, &error).await; return; }
        };
        log::regular(&format!("command by {} in {}: {} {}", context.user_name, context.broadcaster_name, self.name, raw.join(" ")));
        let event_uuid = format!("command_{}", uuid::Uuid::new_v4());
        message_links::link_message_to_event(Some(context.message_id.as_str()).filter(|id| !id.is_empty()), Some(&event_uuid));
        (self.handler)(parsed, context).await;
    }
}

/// Info, SetGame, ToggleErrorMessage, FollowAge, SubTime and Music, in TS registration order.
/// PORT-LINK(giveaway): GiveawayEnterCommand.
pub fn commands() -> Vec<Command> {
    vec![
        Spec::new("info", |_, context| Box::pin(async move { context.reply(&translate("info.about", &[])).await; })).build(),
        Spec::new("setgame", |params, context| Box::pin(set_game(params, context)))
            .params(vec![Param::new("gameName", Kind::All).labeled("game")]).moderators_only().build(),
        Spec::new("toggleerror", |_, context| Box::pin(toggle_error(context))).moderators_only().build(),
        Spec::new("followage", |params, context| Box::pin(follow_age(params, context))).params(vec![Param::new("user", Kind::User).optional()]).build(),
        Spec::new("subtime", |params, context| Box::pin(sub_time(params, context))).params(vec![Param::new("user", Kind::User).optional()]).build(),
        Spec::new("music", |params, context| Box::pin(music(params, context))).params(music_params()).primary_channel_only().build(),
    ]
}

/// TS `buildOverviewCommand`: every command that is not a switched-off file command.
pub fn overview(names: Vec<String>) -> Command {
    let run: Run = Arc::new(move |_, context| {
        let names = names.clone();
        Box::pin(async move {
            let list = names.iter().filter(|name| super::config::is_enabled(name).unwrap_or(true)).cloned().collect::<Vec<_>>().join(", ");
            context.reply(&translate("commands.overview", &[("commands", list)])).await;
        })
    });
    Command::new(OVERVIEW, Vec::new(), 0.0, 0.0, run)
}

async fn toggle_error(context: Context) {
    let show = !state::show_error_message();
    state::set_show_error_message(show);
    context.reply(&translate(if show { "errors.enabled" } else { "errors.disabled" }, &[])).await;
}

async fn set_game(params: Map<String, Value>, context: Context) {
    let Some(client) = client() else { return };
    let name = params.get("gameName").and_then(Value::as_str).unwrap_or_default();
    let game = match client.game_by_name(name).await {
        Ok(game) => game,
        Err(error) => { log::warn(&format!("game lookup for {name} failed: {error:#}")); return; }
    };
    let Some(game) = game else { context.reply(&translate("game.not_found", &[])).await; return };
    log::regular(&format!("update game to {}", game["name"].as_str().unwrap_or_default()));
    if let Err(error) = client.update_channel_game(game["id"].as_str().unwrap_or_default()).await { log::warn(&format!("command setgame failed: {error:#}")); }
}

/// The user a `!followage`/`!subtime` is about: the parameter, or whoever wrote the message.
fn target(params: &Map<String, Value>, context: &Context) -> String {
    let user = params.get("user").unwrap_or(&Value::Null);
    [&user["name"], &user["displayName"]].iter().find_map(|value| value.as_str().filter(|text| !text.is_empty()))
        .map_or_else(|| context.user_name.clone(), str::to_owned)
}

async fn follow_age(params: Map<String, Value>, context: Context) {
    let Some(client) = client() else { return };
    let target = target(&params, &context);
    let info = match users::get_user_info(&client, &target).await {
        Ok(info) => info,
        Err(error) => { log::warn(&format!("command followage failed: {error:#}")); return; }
    };
    let Some(info) = info else { context.reply(&translate("followage.user_not_found", &[("user", target)])).await; return };
    let user = info["display_name"].as_str().unwrap_or_default().to_owned();
    let Some(followed_at) = info["follow"]["followed_at"].as_str().filter(|date| !date.is_empty()) else {
        context.reply(&translate("followage.not_following", &[("user", user)])).await;
        return;
    };
    let since = chrono::DateTime::parse_from_rfc3339(followed_at).map_or(0, |date| date.timestamp_millis());
    let duration = format_duration_since(since, chrono::Utc::now().timestamp_millis());
    context.reply(&translate("followage.following_for", &[("user", user), ("duration", duration)])).await;
}

fn unit(value: i64, singular: &str, plural: &str) -> String {
    translate(if value == 1 { singular } else { plural }, &[("value", value.to_string())])
}

/// TS `formatDurationSince`: years of 365 days, months of 30 days, then days; never empty.
fn format_duration_since(since_ms: i64, now_ms: i64) -> String {
    let total_days = (now_ms - since_ms).max(0) / (24 * 60 * 60 * 1000);
    let (years, months, days) = (total_days / 365, (total_days % 365) / 30, (total_days % 365) % 30);
    let mut parts = Vec::new();
    if years > 0 { parts.push(unit(years, "followage.duration_year_one", "followage.duration_year_other")); }
    if months > 0 { parts.push(unit(months, "followage.duration_month_one", "followage.duration_month_other")); }
    if days > 0 || parts.is_empty() { parts.push(unit(days, "followage.duration_day_one", "followage.duration_day_other")); }
    parts.join(", ")
}

fn format_tier(tier: &str) -> String {
    match tier {
        "1000" => translate("subtime.tier_1", &[]),
        "2000" => translate("subtime.tier_2", &[]),
        "3000" => translate("subtime.tier_3", &[]),
        "" => translate("subtime.tier_unknown", &[]),
        other => other.to_owned(),
    }
}

async fn sub_time(params: Map<String, Value>, context: Context) {
    let Some(client) = client() else { return };
    let target = target(&params, &context);
    // The caller's own badge carries the exact cumulative months; keep them before reading the user info.
    if params.get("user").is_none_or(Value::is_null) || target.to_lowercase() == context.user_name.to_lowercase() {
        sub_months::remember_from_badge_info(&context.user_id, &context.badge_info).await;
    }
    let info = match users::get_user_info(&client, &target).await {
        Ok(info) => info,
        Err(error) => { log::warn(&format!("command subtime failed: {error:#}")); return; }
    };
    let Some(info) = info else { context.reply(&translate("subtime.user_not_found", &[("user", target)])).await; return };
    let user = info["display_name"].as_str().unwrap_or_default().to_owned();
    let subscription = &info["subscription"];
    if subscription.is_null() {
        context.reply(&translate("subtime.not_subscribed", &[("user", user)])).await;
        return;
    }
    let months = subscription["months"].as_u64().filter(|months| *months > 0);
    let variables = [("user", user), ("tier", format_tier(subscription["tier"].as_str().unwrap_or_default())),
        ("gifted", if subscription["is_gift"] == true { translate("subtime.gifted", &[]) } else { String::new() }),
        ("months", months.map(|months| months.to_string()).unwrap_or_default())];
    context.reply(&translate(if months.is_some() { "subtime.subscribed_with_months" } else { "subtime.subscribed" }, &variables)).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DAY: i64 = 24 * 60 * 60 * 1000;

    #[test]
    fn follow_duration_uses_365_and_30_day_units() {
        let text = |days: i64| format_duration_since(0, days * DAY);
        assert_eq!(text(0), "0 days");
        assert_eq!(text(1), "1 day");
        assert_eq!(text(30), "1 month");
        assert_eq!(text(31), "1 month, 1 day");
        assert_eq!(text(365), "1 year");
        assert_eq!(text(365 * 2 + 65), "2 years, 2 months, 5 days");
        assert_eq!(format_duration_since(5 * DAY, 0), "0 days", "a follow date in the future counts as zero");
    }

    #[test]
    fn tiers_are_named() {
        assert_eq!((format_tier("2000").as_str(), format_tier("").as_str(), format_tier("Prime").as_str()), ("Tier 2", "unknown tier", "Prime"));
    }

    #[test]
    fn target_prefers_the_parameter() {
        let context = Context { user_name: "viewer".into(), ..Context::default() };
        assert_eq!(target(&Map::new(), &context), "viewer");
        let params = json!({"user": {"name": "bob", "displayName": "Bob"}}).as_object().unwrap().clone();
        assert_eq!(target(&params, &context), "bob");
        let params = json!({"user": {"name": "", "displayName": "Bob"}}).as_object().unwrap().clone();
        assert_eq!(target(&params, &context), "Bob");
    }

    #[test]
    fn builtins_are_registered_in_ts_order() {
        let names: Vec<_> = commands().iter().map(|command| command.name.clone()).collect();
        assert_eq!(names, ["info", "setgame", "toggleerror", "followage", "subtime", "music"]);
    }
}

fn music_params() -> Vec<Param> {
    let mut control = Param::new("control", Kind::Subcommand).optional();
    control.subcommands = ["next", "prev", "volume", "play", "pause"].map(str::to_owned).to_vec();
    vec![control, Param::new("volume", Kind::Number).optional()]
}

/// TS `MusicCommand`: anyone asks for the song, the controls are for moderators.
async fn music(params: Map<String, Value>, context: Context) {
    use crate::music;
    let Some(control) = params.get("control").and_then(Value::as_str) else {
        music::sync().await;
        music::show();
        context.reply(&music::song_text()).await;
        return;
    };
    if !permissions::has_moderator(&context.broadcaster_name, &context.user_id) && !context.is_broadcaster() {
        log::warn(&format!("permission denied: {} in {}", context.user_name, context.broadcaster_name));
        if state::show_error_message() { context.reply(&translate("commands.permission_denied", &[])).await; }
        return;
    }
    match control {
        "play" => { music::play().await; context.reply(&translate("music.play", &[])).await; }
        "pause" => { music::pause().await; context.reply(&translate("music.pause", &[])).await; }
        "next" => { music::next().await; context.reply(&translate("music.next", &[])).await; }
        "prev" => { music::back().await; context.reply(&translate("music.prev", &[])).await; }
        "volume" => {
            let Some(volume) = params.get("volume").and_then(Value::as_f64) else {
                params::reply_error(&context, "music", &["volume".to_owned()], &music_params(), &params::ParamError::Missing(1)).await;
                return;
            };
            if !(0.0..=100.0).contains(&volume) { context.reply(&translate("music.volume_range", &[])).await; return; }
            music::set_volume(volume).await;
            context.reply(&translate("music.volume_set", &[("volume", crate::macros::js::to_string(&params["volume"]))])).await;
        }
        _ => {}
    }
}
