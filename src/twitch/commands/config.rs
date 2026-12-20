//! Commands from files (TS TwitchCommands.ts): `commands/*.yaml|yml|json` of the config folder,
//! their temporary runtime overrides, and running them when a chat message triggers one.
use super::{params::{self, js_number, js_truthy, number_value, UserParam}, state, Command, Context, Run};
use crate::{config::{file::get_config_files, settings}, interactions::{self, queue::Source}, internal::log, locale::translate, macros, macros::template::to_js_string,
    server::registry, text, twitch::{access, client, message_links, permissions, shield}};
use crate::database::{currencies::{charge_command_costs, find, normalize_command_costs, ChargedCost, CommandCost, CommandCostResult}, users::UserIdentity};
use anyhow::{bail, Result};
use serde_json::{json, Map, Value};
use std::{collections::HashSet, path::Path, sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex, RwLock}};

const FOLDER: &str = "commands";

/// Settings a macro or the panel may change temporarily (TS `COMMAND_RUNTIME_SETTINGS`).
const RUNTIME_SETTINGS: &[&str] = &["userCooldown", "globalCooldown", "single_use", "user_list_mode", "users", "requiresBroadcaster", "requiresMod", "requiresVip",
    "requiresFollower", "minimumFollowSeconds", "requiresSubscriber", "minimumSubTier", "minimumSubMonths", "require_follower", "minimum_follow_seconds",
    "require_subscriber", "minimum_sub_tier", "minimum_sub_months"];

/// Settings that are read when the command is registered, so changing them rebuilds the commands.
const REGISTRATION_SETTINGS: &[&str] = &["aliases", "userCooldown", "globalCooldown"];

/// File commands in the order they were loaded, with `file` (path inside the folder) added.
static FILES: RwLock<Vec<(String, Value)>> = RwLock::new(Vec::new());
static OVERRIDES: RwLock<Vec<(String, Map<String, Value>)>> = RwLock::new(Vec::new());

fn files() -> Vec<(String, Value)> { FILES.read().unwrap_or_else(|e| e.into_inner()).clone() }

fn file_config(name: &str) -> Option<Value> {
    FILES.read().unwrap_or_else(|e| e.into_inner()).iter().find(|(key, _)| key == name).map(|(_, config)| config.clone())
}

fn overrides_of(name: &str) -> Option<Map<String, Value>> {
    OVERRIDES.read().unwrap_or_else(|e| e.into_inner()).iter().find(|(key, _)| key == name).map(|(_, map)| map.clone())
}

fn set_overrides(name: &str, map: Option<Map<String, Value>>) {
    let mut all = OVERRIDES.write().unwrap_or_else(|e| e.into_inner());
    all.retain(|(key, _)| key != name);
    if let Some(map) = map { all.push((name.to_owned(), map)); }
}

/// TS `getEffectiveCommandConfig`: the file plus the temporary overrides.
pub fn effective(name: &str) -> Option<Value> {
    let mut config = file_config(name)?;
    if let (Some(object), Some(overrides)) = (config.as_object_mut(), overrides_of(name)) {
        for (key, value) in overrides { object.insert(key, value); }
    }
    Some(config)
}

fn default_enabled(config: &Value) -> bool { config.get("enabled") != Some(&Value::Bool(false)) }

/// Whether a command file with this name exists and is currently enabled (for the overview).
pub fn is_enabled(name: &str) -> Option<bool> {
    let config = file_config(name)?;
    Some(state::runtime_enabled(name, default_enabled(&config)))
}

// --- value normalizers (TS normalizeString & co.) -------------------------------------------

/// First of the keys that is neither missing nor null (TS `a ?? b`).
pub(super) fn pick<'a>(source: &'a Value, keys: &[&str]) -> &'a Value {
    keys.iter().filter_map(|key| source.get(*key)).find(|value| !value.is_null()).unwrap_or(&Value::Null)
}

pub(super) fn normalize_string(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(text) => {
            let trimmed = text.trim();
            let chars: Vec<char> = trimmed.chars().collect();
            let quoted = chars.len() >= 2 && matches!((chars[0], chars[chars.len() - 1]), ('"', '"') | ('\'', '\''));
            Some(if quoted { chars[1..chars.len() - 1].iter().collect() } else { trimmed.to_owned() })
        }
        other => Some(to_js_string(other)),
    }
}

pub(super) fn normalize_array(value: &Value) -> Vec<Value> {
    match value {
        Value::Array(items) => items.clone(),
        Value::String(text) if !text.is_empty() => serde_json::from_str::<Value>(text).ok().and_then(|parsed| parsed.as_array().cloned()).unwrap_or_default(),
        _ => Vec::new(),
    }
}

pub(super) fn normalize_boolean(value: &Value) -> bool {
    if let Value::Bool(flag) = value { return *flag; }
    let text = if value.is_null() { String::new() } else { to_js_string(value).trim().to_lowercase() };
    match text.as_str() {
        "true" | "1" | "yes" | "on" | "enable" | "enabled" => true,
        "false" | "0" | "no" | "off" | "disable" | "disabled" => false,
        _ => js_truthy(value),
    }
}

fn lowered(value: &Value, default: &str) -> String {
    if value.is_null() { default.to_owned() } else { to_js_string(value).trim().to_lowercase() }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum SingleUse { None, User, Global }

pub(super) fn normalize_single_use(value: &Value) -> SingleUse {
    match lowered(value, "none").as_str() { "user" => SingleUse::User, "global" => SingleUse::Global, _ => SingleUse::None }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum ListMode { None, Blacklist, Whitelist }

pub(super) fn normalize_list_mode(value: &Value) -> ListMode {
    match lowered(value, "none").as_str() { "blacklist" => ListMode::Blacklist, "whitelist" => ListMode::Whitelist, _ => ListMode::None }
}

pub(super) fn normalize_user_name(value: &Value) -> String {
    let text = if value.is_null() { String::new() } else { to_js_string(value) };
    text.trim().trim_start_matches('@').to_lowercase()
}

fn aliases_of(config: &Value) -> Vec<Value> { normalize_array(pick(config, &["alias", "aliases"])) }

fn cooldown(value: &Value) -> f64 {
    let number = match value { Value::Number(number) => number.as_f64(), Value::String(text) => js_number(text), _ => None };
    number.filter(|number| number.is_finite() && *number > 0.0).unwrap_or(0.0)
}

/// TS `formatCommandCosts`: `5 Coins + 2 Gems`.
fn format_costs(costs: &[CommandCost]) -> String {
    costs.iter().map(|cost| format!("{} {}", cost.amount, find(&cost.currency).map_or(cost.currency.clone(), |currency| currency.name))).collect::<Vec<_>>().join(" + ")
}

// --- loading ----------------------------------------------------------------------------------

pub(super) fn command_name(config: &Value, path: &Path) -> Option<String> {
    normalize_string(&config["name"]).or_else(|| path.file_stem().map(|stem| stem.to_string_lossy().into_owned()))
}

/// TS `loadCommandsFromFiles`.
pub async fn load_from_files() {
    let manager = get_config_files();
    let paths = match manager.walk_configs(FOLDER).await {
        Ok(paths) => paths,
        Err(error) => { log::warn(&format!("failed to list command files: {error}")); Vec::new() }
    };
    log::regular(&format!("detected command config files: {}", paths.len()));
    let mut loaded: Vec<(String, Value)> = Vec::new();
    for path in paths {
        let relative = path.strip_prefix(FOLDER).unwrap_or(&path).to_string_lossy().replace('\\', "/");
        // The cache may hold an older copy (the file was edited by hand): TS always read the disk.
        if let Err(error) = manager.invalidate(&path).await { log::warn(&format!("command cache invalidation failed for {}: {error}", path.display())); }
        let config = match manager.read_config(&path).await {
            Ok(Value::Null) => json!({}),
            Ok(config @ Value::Object(_)) => config,
            Ok(_) => { log::warn(&format!("failed to load command file {}: not a mapping", path.display())); continue; }
            Err(error) => { log::warn(&format!("failed to load command file {}: {error}", path.display())); continue; }
        };
        let Some(name) = command_name(&config, &path) else { continue };
        if name.is_empty() { log::warn(&format!("skip command config without name: {}", path.display())); continue; }
        let mut config = config;
        config["file"] = Value::String(relative.clone());
        log::regular(&format!("loaded command config: {name} (file={relative}, macro={}, aliases={}, params={})",
            normalize_string(&config["macro"]).unwrap_or_else(|| format!("command_{name}")),
            aliases_of(&config).iter().map(to_js_string).collect::<Vec<_>>().join(","),
            normalize_array(&config["params"]).len()));
        // A later file with the same name replaces the earlier one, keeping its place (a JS object key).
        match loaded.iter_mut().find(|(key, _)| *key == name) { Some(entry) => entry.1 = config, None => loaded.push((name, config)) }
    }
    log::regular(&format!("loaded command configs total: {}", loaded.len()));
    state::reset(&loaded);
    *FILES.write().unwrap_or_else(|e| e.into_inner()) = loaded;
    OVERRIDES.write().unwrap_or_else(|e| e.into_inner()).clear();
    notify_update();
}

fn notify_update() { registry::notify("notify_commands_update", json!({"commands": configured_commands()})); }

/// TS `getConfiguredCommands`.
pub fn configured_commands() -> Value {
    let mut result = Map::new();
    for (name, config) in files() { result.insert(name.clone(), configured(&name, &config)); }
    Value::Object(result)
}

fn configured(name: &str, config: &Value) -> Value {
    let mut config = config.clone();
    config["runtime_enabled"] = json!(state::runtime_enabled(name, default_enabled(&config)));
    config["runtime_settings"] = Value::Object(overrides_of(name).unwrap_or_default());
    config
}

/// TS `resolveCommandName`: the command a name or alias belongs to (case-insensitive, `!` ignored).
pub fn resolve_command_name(name: &str) -> Option<String> {
    let normalized = name.trim().trim_start_matches('!').to_lowercase();
    if normalized.is_empty() { return None; }
    let giveaway = settings::section("giveaway")["giveawayCommand"].as_str().unwrap_or_default().to_owned();
    if normalized == giveaway.to_lowercase() { return Some(giveaway); }
    for (command, file) in files() {
        if command.to_lowercase() == normalized { return Some(command); }
        let config = effective(&command).unwrap_or(file);
        if aliases_of(&config).iter().any(|alias| to_js_string(alias).trim().trim_start_matches('!').to_lowercase() == normalized) { return Some(command); }
    }
    None
}

// --- runtime settings ------------------------------------------------------------------------

fn command_key(name: &str) -> Result<String> {
    let name = name.trim().trim_start_matches('!');
    if name.is_empty() { bail!("command name is required"); }
    if file_config(name).is_none() { bail!("command not found: {name}"); }
    Ok(name.to_owned())
}

fn runtime_array(value: &Value) -> Vec<Value> {
    match value {
        Value::Array(items) => items.clone(),
        Value::Null => Vec::new(),
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() { return Vec::new(); }
            if trimmed.starts_with('[') && trimmed.ends_with(']') {
                if let Some(items) = serde_json::from_str::<Value>(trimmed).ok().and_then(|parsed| parsed.as_array().cloned()) { return items; }
            }
            trimmed.split([',', '\n']).map(str::trim).filter(|entry| !entry.is_empty()).map(|entry| Value::String(entry.to_owned())).collect()
        }
        other => vec![other.clone()],
    }
}

/// TS `normalizeRuntimeCommandSetting`; `Null` stands for JS `undefined` (clears the file's value).
fn normalize_runtime_setting(setting: &str, value: &Value) -> Result<Value> {
    Ok(match setting {
        "users" => Value::Array(runtime_array(value).iter().map(|entry| if entry.is_null() { String::new() } else { to_js_string(entry).trim().to_owned() })
            .filter(|entry| !entry.is_empty()).map(Value::String).collect()),
        "userCooldown" | "globalCooldown" | "minimumFollowSeconds" | "minimumSubTier" | "minimumSubMonths" | "minimum_follow_seconds" | "minimum_sub_tier" | "minimum_sub_months" => {
            if value.is_null() || value == &json!("") { return Ok(Value::Null); }
            match js_number(&to_js_string(value)).filter(|number| number.is_finite() && *number >= 0.0) {
                Some(number) => number_value(number),
                None => bail!("{setting} must be a positive number"),
            }
        }
        "single_use" => json!(match normalize_single_use(value) { SingleUse::User => "user", SingleUse::Global => "global", SingleUse::None => "none" }),
        "user_list_mode" => json!(match normalize_list_mode(value) { ListMode::Blacklist => "blacklist", ListMode::Whitelist => "whitelist", ListMode::None => "none" }),
        "requiresBroadcaster" | "requiresMod" | "requiresVip" | "requiresFollower" | "requiresSubscriber" | "require_follower" | "require_subscriber" => json!(normalize_boolean(value)),
        _ => bail!("unsupported command runtime setting: {setting}"),
    })
}

fn current(name: &str) -> Value { configured_commands()[name].clone() }

/// TS `setConfiguredCommandRuntimeSettings`.
pub fn set_runtime_settings(name: &str, settings: &Map<String, Value>) -> Result<Value> {
    let name = command_key(name)?;
    if settings.is_empty() { return Ok(current(&name)); }
    let mut normalized = Map::new();
    let mut needs_rebuild = false;
    for (setting, value) in settings {
        if !RUNTIME_SETTINGS.contains(&setting.as_str()) { bail!("unsupported command runtime setting: {setting}"); }
        normalized.insert(setting.clone(), normalize_runtime_setting(setting, value)?);
        needs_rebuild |= REGISTRATION_SETTINGS.contains(&setting.as_str());
    }
    let mut merged = overrides_of(&name).unwrap_or_default();
    merged.extend(normalized.clone());
    set_overrides(&name, Some(merged));
    log::regular(&format!("command {name} temporary settings = {}", Value::Object(normalized)));
    notify_update();
    if needs_rebuild { super::rebuild(); }
    Ok(current(&name))
}

/// TS `resetConfiguredCommandRuntimeSetting`: one setting, `enabled`, or (without a setting) everything.
pub fn reset_runtime_setting(name: &str, setting: Option<&str>) -> Result<Value> {
    let name = command_key(name)?;
    let default = default_enabled(&file_config(&name).unwrap_or_default());
    let setting = setting.map(str::trim).filter(|setting| !setting.is_empty());
    match setting {
        None => {
            let previous = overrides_of(&name).unwrap_or_default();
            set_overrides(&name, None);
            state::set_runtime_enabled(&name, default)?;
            log::regular(&format!("command {name} temporary settings reset"));
            notify_update();
            if previous.keys().any(|key| REGISTRATION_SETTINGS.contains(&key.as_str())) { super::rebuild(); }
        }
        Some("enabled") => {
            state::set_runtime_enabled(&name, default)?;
            log::regular(&format!("command {name} temporary enabled state reset"));
            notify_update();
        }
        Some(setting) => {
            if !RUNTIME_SETTINGS.contains(&setting) { bail!("unsupported command runtime setting: {setting}"); }
            let mut overrides = overrides_of(&name);
            let had = overrides.as_mut().is_some_and(|map| map.remove(setting).is_some());
            set_overrides(&name, overrides.filter(|map| !map.is_empty()));
            if had {
                log::regular(&format!("command {name} temporary setting {setting} reset"));
                notify_update();
                if REGISTRATION_SETTINGS.contains(&setting) { super::rebuild(); }
            }
        }
    }
    Ok(current(&name))
}

/// TS `setConfiguredCommandRuntimeEnabled`.
pub fn set_runtime_enabled(name: &str, enabled: bool) -> Result<Value> {
    let name = command_key(name)?;
    state::set_runtime_enabled(&name, enabled)?;
    log::regular(&format!("command {name} temporarily {}", if enabled { "enabled" } else { "disabled" }));
    notify_update();
    Ok(current(&name))
}

/// TS `toggleConfiguredCommandRuntimeEnabled`.
pub fn toggle_runtime_enabled(name: &str) -> Result<Value> {
    let name = command_key(name)?;
    let enabled = state::toggle_runtime_enabled(&name, default_enabled(&file_config(&name).unwrap_or_default()))?;
    log::regular(&format!("command {name} temporarily {}", if enabled { "enabled" } else { "disabled" }));
    notify_update();
    let mut result = current(&name);
    result["runtime_enabled"] = json!(enabled);
    Ok(result)
}

// --- building and running -------------------------------------------------------------------

/// What single-use commands remember (per command object, so a rebuild forgets it, like in TS).
#[derive(Default)]
struct Used { global: AtomicBool, users: Mutex<HashSet<String>> }

/// TS `buildConfigCommands`.
pub fn build_commands() -> Vec<Command> {
    let loaded = files();
    log::regular(&format!("register configured commands: {}", loaded.len()));
    let giveaway = settings::section("giveaway")["giveawayCommand"].as_str().unwrap_or_default().trim().trim_start_matches('!').to_lowercase();
    let mut commands = Vec::new();
    for (name, file) in loaded {
        let config = effective(&name).unwrap_or(file);
        let aliases: Vec<String> = aliases_of(&config).iter().map(to_js_string).collect();
        let strip = |text: &str| text.trim().trim_start_matches('!').to_lowercase();
        // The giveaway command is reserved: both handlers would otherwise answer the same trigger.
        if strip(&name) == giveaway || aliases.iter().any(|alias| strip(alias) == giveaway) {
            log::warn(&format!("skip configured command {name}: name or alias conflicts with giveaway command {giveaway}"));
            continue;
        }
        log::regular(&format!("register command file: {name} (file={}, macro={}, aliases={})", config["file"].as_str().unwrap_or("-"), normalize_string(&config["macro"]).unwrap_or_else(|| "-".into()), aliases.join(",")));
        let used = Arc::new(Used::default());
        let command_name = name.clone();
        let run: Run = Arc::new(move |params, context| {
            let (name, used) = (command_name.clone(), used.clone());
            Box::pin(async move { execute(&name, &used, params, context).await })
        });
        commands.push(Command::new(&name, aliases, cooldown(&config["userCooldown"]), cooldown(&config["globalCooldown"]), run));
    }
    commands
}

async fn reply_error(context: &Context, message: String) {
    if state::show_error_message() { context.reply(&message).await; }
}

/// The reply for a failed access requirement (TS `replyAccessRequirementError`), unless error replies are off.
pub async fn reply_access_error(context: &Context, result: &access::Access) {
    if !state::show_error_message() { return; }
    let data = &result.data;
    let key = format!("eligibility.{}", result.code.unwrap_or("user_not_found"));
    let message = translate(&key, &[
        ("duration", access::format_duration(data["required_seconds"].as_f64().unwrap_or(0.0))),
        ("months", data["required_months"].as_f64().map_or(0, |months| months as i64).to_string()),
        ("tier", access::format_sub_tier(data["required_tier"].as_u64().unwrap_or(1000)).to_owned()),
    ]);
    context.reply(&message).await;
}

/// A chat message ran a file command.
async fn execute(name: &str, used: &Used, raw: Vec<String>, context: Context) {
    let Some(option) = effective(name) else { return };
    if !state::runtime_enabled(name, default_enabled(&option)) { return; }

    let spec = params::from_config(&Value::Array(normalize_array(&option["params"])));
    let macro_name = normalize_string(&option["macro"]);
    let asset_name = normalize_string(&option["asset"]);
    let bypass_queue = normalize_boolean(&option["bypass_interaction_queue"]);
    let (strip_emotes, strip_urls) = (normalize_boolean(&option["strip_emotes"]), normalize_boolean(&option["strip_urls"]));
    let single_use = normalize_single_use(pick(&option, &["single_use", "singleUse"]));
    let list_mode = normalize_list_mode(pick(&option, &["user_list_mode", "userListMode"]));
    let user_list: HashSet<String> = normalize_array(pick(&option, &["users", "user_list", "userList"])).iter().map(normalize_user_name).filter(|user| !user.is_empty()).collect();

    log::regular(&format!("command by {} in {}: {name} {}", context.user_name, context.broadcaster_name, raw.join(" ")));

    if js_truthy(&option["enforceSame"]) || js_truthy(&option["enforce_primary"]) {
        let primary = client().and_then(|client| client.primary_channel_id().map(str::to_owned));
        if primary.as_deref() != Some(context.broadcaster_id.as_str()) { return; }
    }

    let user_name = normalize_user_name(&json!(context.user_name));
    let single_use_key = if context.user_id.is_empty() { user_name.clone() } else { context.user_id.clone() };
    if (list_mode == ListMode::Blacklist && user_list.contains(&user_name)) || (list_mode == ListMode::Whitelist && !user_list.contains(&user_name)) {
        log::warn(&format!("command unavailable for {} in {}", context.user_name, context.broadcaster_name));
        reply_error(&context, translate("commands.permission_denied", &[])).await;
        return;
    }
    let already_used = match single_use {
        SingleUse::Global => used.global.load(Ordering::SeqCst),
        SingleUse::User => used.users.lock().unwrap_or_else(|e| e.into_inner()).contains(&single_use_key),
        SingleUse::None => false,
    };
    if already_used {
        log::warn(&format!("single-use command already used by {} in {}", context.user_name, context.broadcaster_name));
        reply_error(&context, translate("commands.already_used", &[])).await;
        return;
    }

    let broadcaster = context.is_broadcaster();
    let denied = (js_truthy(&option["requiresBroadcaster"]) && !broadcaster)
        || (js_truthy(&option["requiresMod"]) && !permissions::has_moderator(&context.broadcaster_name, &context.user_id) && !broadcaster)
        || (js_truthy(&option["requiresVip"]) && !permissions::has_vip(&context.broadcaster_name, &context.user_id) && !broadcaster);
    if denied {
        log::warn(&format!("permission denied: {} in {}", context.user_name, context.broadcaster_name));
        // TS hard-codes this German text for file commands.
        reply_error(&context, "du hast keine Berechtigung auf diesen Befehl!".to_owned()).await;
        return;
    }

    let access = access::check(client().as_deref(), access::Check { user_id: &context.user_id, user_name: &context.user_name, channel_name: &context.broadcaster_name,
        broadcaster_id: &context.broadcaster_id, badge_info: Some(&context.badge_info), requirements: &option }).await;
    if !access.allowed { reply_access_error(&context, &access).await; return; }

    if shield::is_active() && !permissions::has_moderator(&context.broadcaster_name, &context.user_id) && !broadcaster {
        context.reply(&translate("commands.shield_active", &[])).await;
        return;
    }

    let mut parsed = match params::parse(&raw, &spec, UserParam::Full, true).await {
        Ok(parsed) => parsed,
        Err(error) => { params::reply_error(&context, name, &raw, &spec, &error).await; return; }
    };
    for param in spec.iter().filter(|param| matches!(param.kind, params::Kind::All | params::Kind::String)) {
        let Some(Value::String(text)) = parsed.get(&param.name) else { continue };
        let mut value = text.clone();
        if strip_emotes { value = text::strip_emotes(&value, &context.emote_names); }
        if strip_urls { value = text::strip_urls_and_normalize_whitespace(&value); }
        parsed.insert(param.name.clone(), Value::String(value));
    }

    // Charged last, so nobody pays for a command that is rejected anyway; the broadcaster is free.
    let costs = normalize_command_costs(pick(&option, &["costs", "cost"]));
    let mut paid: Vec<Value> = Vec::new();
    if !costs.is_empty() && !broadcaster {
        let user = UserIdentity { id: context.user_id.clone(), login: context.user_name.clone(), display_name: context.user_display_name.clone() };
        match charge_command_costs(&user, &costs, &format!("command !{name}")).await {
            Ok(CommandCostResult::Charged(charged)) => {
                if !charged.is_empty() { log::regular(&format!("command {name}: {} paid {}", context.user_name, format_costs(&costs))); }
                paid = charged.iter().map(ChargedCost::to_json).collect();
            }
            Ok(CommandCostResult::Failed { reason: "insufficient_funds", cost: Some(cost) }) => {
                context.reply(&translate("currency.command_insufficient_funds", &[
                    ("user", context.user_display_name.clone()), ("command", name.to_owned()), ("price", format_costs(&costs)),
                    ("balance", cost.balance.to_string()), ("currency", cost.currency_name),
                ])).await;
                return;
            }
            Ok(CommandCostResult::Failed { reason: "database_unavailable", .. }) => { context.reply(&translate("currency.unavailable", &[])).await; return; }
            Ok(CommandCostResult::Failed { .. }) => { log::warn(&format!("command {name} has a cost in an unknown money system - command blocked")); return; }
            Err(error) => { log::warn(&format!("charging command {name} failed: {error:#}")); return; }
        }
    }

    match single_use {
        SingleUse::Global => used.global.store(true, Ordering::SeqCst),
        SingleUse::User => { used.users.lock().unwrap_or_else(|e| e.into_inner()).insert(single_use_key); }
        SingleUse::None => {}
    }

    let event_uuid = format!("command_{}", uuid::Uuid::new_v4());
    message_links::link_message_to_event(Some(&context.message_id).filter(|id| !id.is_empty()).map(String::as_str), Some(&event_uuid));

    let command_context = json!({"messageId": context.message_id, "userId": context.user_id, "userName": context.user_name, "userDisplayName": context.user_display_name,
        "broadcasterId": context.broadcaster_id, "broadcasterName": context.broadcaster_name});
    let mut data = Map::new();
    data.insert("eventUuid".into(), json!(event_uuid));
    data.insert("command".into(), json!(name));
    data.insert("params".into(), Value::Object(parsed.clone()));
    data.extend(command_context.as_object().cloned().unwrap_or_default());
    data.insert("context".into(), command_context);
    data.insert("costs".into(), Value::Array(paid));
    data.extend(parsed);

    log::regular(&format!("command by {} in {}: {name} {}", context.user_name, context.broadcaster_name, raw.join(" ")));
    let asset_config = match &asset_name {
        Some(asset) => {
            let config = crate::overlay::assets::get(asset).await;
            if config.is_none() { log::warn(&format!("command {name} asset was not found: {asset}")); }
            config.map(|config| (asset.clone(), config))
        }
        None => None,
    };
    if asset_config.is_none() && macro_name.is_none() { return; }
    let has_macro = macro_name.is_some();
    // `Number(asset.duration ?? 15) || 0`
    let asset_config_duration = asset_config.as_ref().map(|(_, config)| {
        Some(config.get("duration").filter(|d| !d.is_null()).map_or(15.0, crate::macros::js::to_number)).filter(|d| d.is_finite()).unwrap_or(0.0)
    });

    let command_name = name.to_owned();
    let run = move |mut data: Map<String, Value>, interaction: Option<String>| async move {
        if let Some(uuid) = interaction { data.insert("interactionUuid".into(), Value::String(uuid)); }
        if let Some((asset, config)) = asset_config {
            crate::twitch::users::attach_user_variables(&mut data, &[config.clone()]).await;
            let field = |key: &str| config.get(key).filter(|v| !v.is_null()).cloned();
            let mut alert = Map::new();
            let mut put = |key: &str, value: Option<Value>| { if let Some(value) = value { alert.insert(key.to_owned(), value); } };
            put("asset", Some(json!(asset)));
            put("sound", field("sound"));
            put("duration", Some(field("duration").unwrap_or(json!(15))));
            put("color", field("color"));
            put("icon", field("icon"));
            put("message", Some(field("message").unwrap_or(json!(""))));
            put("event-uuid", data.get("eventUuid").cloned());
            put("interaction_uuid", data.get("interactionUuid").cloned());
            put("speak", Some(json!(false)));
            for key in ["video", "wled", "volume", "image", "channel"] { put(key, field(key)); }
            for key in ["start_macros", "idle_macros", "end_macros"] { put(key, Some(field(key).unwrap_or(json!([])))); }
            let mut variables = data.clone();
            variables.insert("asset".into(), json!(asset));
            put("variables", Some(Value::Object(variables)));
            crate::overlay::alerts::add(alert);
            log::regular(&format!("command {command_name} triggered asset: {asset}"));
        }
        if let Some(macro_name) = macro_name { macros::trigger(&macro_name, data).await; }
    };
    if bypass_queue {
        run(data, None).await;
        return;
    }
    let estimated_duration = match (&asset_config_duration, has_macro) {
        (Some(duration), false) => *duration,
        _ => 0.0,
    };
    interactions::enqueue(interactions::Options {
        uuid: Some(event_uuid),
        name: format!("Command: !{name}"),
        source: Source::Command,
        estimated_duration,
        execute: move |interaction: interactions::queue::Interaction| async move {
            run(data, Some(interaction.uuid)).await;
            Ok(())
        },
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_arrays_and_booleans_normalize_like_ts() {
        assert_eq!(normalize_string(&json!("  'hi'  ")), Some("hi".into()));
        assert_eq!(normalize_string(&json!("\"")), Some("\"".into()), "a lone quote stays");
        assert_eq!(normalize_string(&json!(5)), Some("5".into()));
        assert_eq!(normalize_string(&Value::Null), None);
        assert_eq!(normalize_array(&json!("[\"a\",\"b\"]")), [json!("a"), json!("b")]);
        assert!(normalize_array(&json!("a,b")).is_empty() && normalize_array(&json!({})).is_empty());
        assert!(normalize_boolean(&json!("Yes")) && !normalize_boolean(&json!("off")) && normalize_boolean(&json!("maybe")) && !normalize_boolean(&Value::Null));
        assert_eq!(normalize_single_use(&json!(" GLOBAL ")), SingleUse::Global);
        assert_eq!(normalize_list_mode(&json!("x")), ListMode::None);
        assert_eq!(normalize_user_name(&json!(" @@Bob ")), "bob");
    }

    #[test]
    fn runtime_settings_are_validated() {
        assert_eq!(normalize_runtime_setting("userCooldown", &json!("12")).unwrap(), json!(12));
        assert_eq!(normalize_runtime_setting("userCooldown", &json!("")).unwrap(), Value::Null);
        assert!(normalize_runtime_setting("globalCooldown", &json!(-1)).is_err());
        assert!(normalize_runtime_setting("globalCooldown", &json!("abc")).is_err());
        assert_eq!(normalize_runtime_setting("users", &json!("a, b\nc")).unwrap(), json!(["a", "b", "c"]));
        assert_eq!(normalize_runtime_setting("users", &json!("[\"x\", \" \"]")).unwrap(), json!(["x"]));
        assert_eq!(normalize_runtime_setting("single_use", &json!("User")).unwrap(), json!("user"));
        assert_eq!(normalize_runtime_setting("requiresMod", &json!("on")).unwrap(), json!(true));
        assert!(normalize_runtime_setting("macro", &json!("x")).is_err());
    }

    #[test]
    fn cooldowns_read_numbers_and_numeric_text() {
        assert_eq!((cooldown(&json!(5)), cooldown(&json!("2.5")), cooldown(&json!(-1)), cooldown(&Value::Null), cooldown(&json!("x"))), (5.0, 2.5, 0.0, 0.0, 0.0));
    }

    #[test]
    fn overrides_win_over_the_file() {
        FILES.write().unwrap().push(("cfg_test_cmd".into(), json!({"name": "cfg_test_cmd", "userCooldown": 5, "alias": ["cfgalias"]})));
        assert_eq!(effective("cfg_test_cmd").unwrap()["userCooldown"], 5);
        let result = set_runtime_settings("!cfg_test_cmd", json!({"userCooldown": 9}).as_object().unwrap()).unwrap();
        assert_eq!(result["runtime_settings"]["userCooldown"], 9);
        assert_eq!(effective("cfg_test_cmd").unwrap()["userCooldown"], 9);
        assert_eq!(resolve_command_name("!CFGALIAS").as_deref(), Some("cfg_test_cmd"));
        assert!(set_runtime_settings("cfg_test_cmd", json!({"macro": "x"}).as_object().unwrap()).is_err());
        assert!(set_runtime_settings("nope_cmd", &Map::new()).is_err());
        reset_runtime_setting("cfg_test_cmd", Some("userCooldown")).unwrap();
        assert_eq!(effective("cfg_test_cmd").unwrap()["userCooldown"], 5);
        assert_eq!(set_runtime_enabled("cfg_test_cmd", false).unwrap()["runtime_enabled"], false);
        assert_eq!(is_enabled("cfg_test_cmd"), Some(false));
        FILES.write().unwrap().retain(|(name, _)| name != "cfg_test_cmd");
    }
}
