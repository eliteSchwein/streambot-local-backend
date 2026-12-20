//! Follower / subscriber / VIP / moderator gating (TS helper/TwitchAccessRequirementHelper.ts),
//! shared by commands and channel point rewards.
use super::{permissions, sub_months, users, TwitchClient};
use serde_json::{json, Value};
use std::collections::HashMap;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Requirements {
    pub require_follower: bool,
    pub minimum_follow_seconds: u64,
    pub require_subscriber: bool,
    /// 0 (none), 1000, 2000 or 3000.
    pub minimum_sub_tier: u64,
    pub minimum_sub_months: u64,
    pub require_vip: bool,
    pub require_moderator: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Access {
    pub allowed: bool,
    pub code: Option<&'static str>,
    pub data: Value,
}

impl Access {
    fn allowed() -> Self { Self { allowed: true, code: None, data: json!({}) } }
    fn denied(code: &'static str) -> Self { Self { allowed: false, code: Some(code), data: json!({}) } }
    fn denied_with(code: &'static str, data: Value) -> Self { Self { allowed: false, code: Some(code), data } }
}

/// First of the keys that is not null/undefined (TS `a ?? b ?? c`).
fn first<'a>(source: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().filter_map(|key| source.get(*key)).find(|value| !value.is_null())
}

/// TS `bool`.
fn truthy(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64() != Some(0.0),
        Some(Value::String(text)) => matches!(text.trim().to_lowercase().as_str(), "true" | "1" | "yes" | "on" | "enabled" | "enable"),
        _ => false,
    }
}

/// TS `Number(value)`, `None` for NaN.
fn js_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::Bool(flag) => Some(f64::from(*flag)),
        Value::String(text) => { let trimmed = text.trim(); if trimmed.is_empty() { Some(0.0) } else { trimmed.parse().ok() } }
        Value::Null => Some(0.0),
        _ => None,
    }
}

/// TS `Math.max(0, Math.floor(number(value, 0)))`.
fn whole(value: Option<&Value>) -> u64 {
    value.and_then(js_number).filter(|number| number.is_finite()).map(|number| number.floor().max(0.0) as u64).unwrap_or(0)
}

fn normalize_tier(value: Option<&Value>) -> u64 {
    let raw: String = match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }.trim().to_lowercase().split_whitespace().collect();
    match raw.as_str() {
        "" | "0" | "none" | "off" => 0,
        "1" | "tier1" | "t1" | "1000" => 1000,
        "2" | "tier2" | "t2" | "2000" => 2000,
        "3" | "tier3" | "t3" | "3000" => 3000,
        other => other.parse::<u64>().ok().filter(|tier| [1000, 2000, 3000].contains(tier)).unwrap_or(0),
    }
}

/// TS `normalizeTwitchAccessRequirements`: accepts the snake_case, camelCase and legacy names.
pub fn normalize(source: &Value) -> Requirements {
    Requirements {
        require_follower: truthy(first(source, &["require_follower", "requiresFollower", "requireFollower"])),
        minimum_follow_seconds: whole(first(source, &["minimum_follow_seconds", "minimumFollowSeconds", "required_follow_time", "requiredFollowTime"])),
        require_subscriber: truthy(first(source, &["require_subscriber", "requiresSubscriber", "requireSubscriber"])),
        minimum_sub_tier: normalize_tier(first(source, &["minimum_sub_tier", "minimumSubTier", "required_sub_plan", "requiredSubPlan"])),
        minimum_sub_months: whole(first(source, &["minimum_sub_months", "minimumSubMonths", "required_sub_time", "requiredSubTime"])),
        require_vip: truthy(first(source, &["require_vip", "requiresVip", "requireVip"])),
        require_moderator: truthy(first(source, &["require_moderator", "requiresMod", "requiresModerator", "requireModerator"])),
    }
}

/// The follow/subscription part of the check, given the user info (TS `getTwitchUserInfo`).
fn check_relation(requirements: &Requirements, info: Option<&Value>, now_ms: i64) -> Access {
    let needs_follow = requirements.require_follower || requirements.minimum_follow_seconds > 0;
    let needs_sub = requirements.require_subscriber || requirements.minimum_sub_tier > 0 || requirements.minimum_sub_months > 0;
    if !needs_follow && !needs_sub { return Access::allowed(); }
    let Some(info) = info else { return Access::denied("user_not_found") };

    if needs_follow {
        let Some(followed_at) = info["follow"]["followed_at"].as_str().filter(|date| !date.is_empty()) else { return Access::denied("follow_required") };
        if requirements.minimum_follow_seconds > 0 {
            let followed = chrono::DateTime::parse_from_rfc3339(followed_at).map(|date| date.timestamp_millis()).unwrap_or(i64::MIN);
            // An unparsable date is NaN in TS, which is never smaller than the requirement.
            let seconds = if followed == i64::MIN { None } else { Some(((now_ms - followed) / 1000).max(0) as u64) };
            if let Some(seconds) = seconds.filter(|seconds| *seconds < requirements.minimum_follow_seconds) {
                return Access::denied_with("follow_too_short", json!({"required_seconds": requirements.minimum_follow_seconds, "current_seconds": seconds}));
            }
        }
    }

    if needs_sub {
        let subscription = &info["subscription"];
        if subscription.is_null() { return Access::denied("subscriber_required"); }
        if requirements.minimum_sub_tier > 0 {
            let tier = js_number(&subscription["tier"]).filter(|tier| tier.is_finite());
            if tier.is_none_or(|tier| tier < requirements.minimum_sub_tier as f64) {
                return Access::denied_with("sub_tier_required", json!({"required_tier": requirements.minimum_sub_tier, "current_tier": tier.unwrap_or(0.0)}));
            }
        }
        if requirements.minimum_sub_months > 0 {
            let months = js_number(&subscription["months"]).filter(|months| months.is_finite()).unwrap_or(0.0);
            if months <= 0.0 {
                return Access::denied_with("sub_time_unknown", json!({"required_months": requirements.minimum_sub_months}));
            }
            if months < requirements.minimum_sub_months as f64 {
                return Access::denied_with("sub_time_required", json!({"required_months": requirements.minimum_sub_months, "current_months": months}));
            }
        }
    }
    Access::allowed()
}

pub struct Check<'a> {
    pub user_id: &'a str,
    pub user_name: &'a str,
    pub channel_name: &'a str,
    pub broadcaster_id: &'a str,
    pub badge_info: Option<&'a HashMap<String, String>>,
    pub requirements: &'a Value,
}

/// TS `checkTwitchAccessRequirements`. The broadcaster always passes.
pub async fn check(client: Option<&TwitchClient>, options: Check<'_>) -> Access {
    let requirements = normalize(options.requirements);
    if options.user_id == options.broadcaster_id { return Access::allowed(); }
    if requirements.require_moderator && !permissions::has_moderator(options.channel_name, options.user_id) { return Access::denied("moderator_required"); }
    if requirements.require_vip && !permissions::has_vip(options.channel_name, options.user_id) { return Access::denied("vip_required"); }
    if let Some(badge_info) = options.badge_info { sub_months::remember_from_badge_info(options.user_id, badge_info).await; }

    let needs_lookup = requirements.require_follower || requirements.minimum_follow_seconds > 0
        || requirements.require_subscriber || requirements.minimum_sub_tier > 0 || requirements.minimum_sub_months > 0;
    if !needs_lookup { return Access::allowed(); }
    let query = if options.user_name.is_empty() { options.user_id } else { options.user_name };
    let info = match client {
        // TS: a failed lookup throws; the caller's error handling logs it and the command is not run.
        Some(client) => users::get_user_info(client, query).await.unwrap_or_else(|error| {
            crate::internal::log::warn(&format!("twitch access check lookup failed for {query}: {error:#}"));
            None
        }),
        None => None,
    };
    check_relation(&requirements, info.as_ref(), chrono::Utc::now().timestamp_millis())
}

/// TS `formatAccessDuration`.
pub fn format_duration(seconds: f64) -> String {
    let value = if seconds.is_finite() { seconds.floor().max(0.0) as u64 } else { 0 };
    if value >= 86400 && value % 86400 == 0 { return format!("{}d", value / 86400); }
    if value >= 3600 && value % 3600 == 0 { return format!("{}h", value / 3600); }
    if value >= 60 && value % 60 == 0 { return format!("{}m", value / 60); }
    format!("{value}s")
}

/// TS `formatSubTier`.
pub fn format_sub_tier(tier: u64) -> &'static str {
    if tier >= 3000 { "Tier 3" } else if tier >= 2000 { "Tier 2" } else { "Tier 1" }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requirements_accept_all_name_variants() {
        let requirements = normalize(&json!({"requiresFollower": "yes", "required_follow_time": "90.7", "required_sub_plan": "Tier 2",
            "minimumSubMonths": 3, "requiresMod": 1, "requireVip": "off"}));
        assert_eq!(requirements, Requirements { require_follower: true, minimum_follow_seconds: 90, require_subscriber: false,
            minimum_sub_tier: 2000, minimum_sub_months: 3, require_vip: false, require_moderator: true });
        assert_eq!(normalize(&json!({})), Requirements::default());
        assert_eq!(normalize(&json!({"minimum_follow_seconds": -5, "minimum_sub_tier": 9000})), Requirements::default());
        // `??` only skips null: an explicit false stops the chain.
        assert!(!normalize(&json!({"require_follower": false, "requiresFollower": true})).require_follower);
    }

    #[test]
    fn tiers() {
        for (input, tier) in [("t1", 1000), ("TIER3", 3000), (" 2 ", 2000), ("3000", 3000), ("none", 0), ("", 0), ("4", 0)] {
            assert_eq!(normalize_tier(Some(&json!(input))), tier, "{input}");
        }
        assert_eq!(normalize_tier(Some(&json!(2000))), 2000);
    }

    fn requirements(source: Value) -> Requirements { normalize(&source) }

    #[test]
    fn no_requirements_allow_even_unknown_users() {
        assert!(check_relation(&Requirements::default(), None, 0).allowed);
    }

    #[test]
    fn follow_checks() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-20T00:00:00Z").unwrap().timestamp_millis();
        let required = requirements(json!({"require_follower": true, "minimum_follow_seconds": 3600}));
        assert_eq!(check_relation(&required, None, now).code, Some("user_not_found"));
        assert_eq!(check_relation(&required, Some(&json!({"follow": null})), now).code, Some("follow_required"));
        let recent = check_relation(&required, Some(&json!({"follow": {"followed_at": "2026-12-19T23:30:00Z"}})), now);
        assert_eq!((recent.code, recent.data), (Some("follow_too_short"), json!({"required_seconds": 3600, "current_seconds": 1800})));
        assert!(check_relation(&required, Some(&json!({"follow": {"followed_at": "2026-12-19T22:00:00Z"}})), now).allowed);
    }

    #[test]
    fn subscription_checks() {
        let required = requirements(json!({"require_subscriber": true, "minimum_sub_tier": 2000, "minimum_sub_months": 6}));
        assert_eq!(check_relation(&required, Some(&json!({"subscription": null})), 0).code, Some("subscriber_required"));
        let low_tier = check_relation(&required, Some(&json!({"subscription": {"tier": "1000", "months": 9}})), 0);
        assert_eq!((low_tier.code, low_tier.data), (Some("sub_tier_required"), json!({"required_tier": 2000, "current_tier": 1000.0})));
        assert_eq!(check_relation(&required, Some(&json!({"subscription": {"tier": "2000", "months": null}})), 0).code, Some("sub_time_unknown"));
        let short = check_relation(&required, Some(&json!({"subscription": {"tier": "3000", "months": 4}})), 0);
        assert_eq!((short.code, short.data), (Some("sub_time_required"), json!({"required_months": 6, "current_months": 4.0})));
        assert!(check_relation(&required, Some(&json!({"subscription": {"tier": "3000", "months": 6}})), 0).allowed);
    }

    #[tokio::test]
    async fn broadcaster_passes_and_roles_are_checked_first() {
        let source = json!({"require_moderator": true, "require_follower": true});
        let options = |user_id| Check { user_id, user_name: "u", channel_name: "access_test_chan", broadcaster_id: "1", badge_info: None, requirements: &source };
        assert!(check(None, options("1")).await.allowed, "the broadcaster always passes");
        assert_eq!(check(None, options("2")).await.code, Some("moderator_required"));
        permissions::add_moderator_permission("access_test_chan", &json!({"userId": "2"}));
        // Moderator now, but the follow lookup is unavailable (no client): user not found.
        assert_eq!(check(None, options("2")).await.code, Some("user_not_found"));
    }

    #[test]
    fn durations_and_tiers_format_like_ts() {
        assert_eq!(format_duration(86400.0 * 2.0), "2d");
        assert_eq!(format_duration(7200.0), "2h");
        assert_eq!(format_duration(120.0), "2m");
        assert_eq!(format_duration(90.0), "90s");
        assert_eq!(format_duration(f64::NAN), "0s");
        assert_eq!((format_sub_tier(1000), format_sub_tier(2000), format_sub_tier(3000), format_sub_tier(0)), ("Tier 1", "Tier 2", "Tier 3", "Tier 1"));
    }
}
