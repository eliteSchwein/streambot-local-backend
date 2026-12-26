//! Money systems (TS CurrencyHelper, `api/Currencies/*`): currencies, balances, the automatic
//! rewards (chat messages, watch time, Twitch events) and command costs.
use super::{events, interaction_log, notify, query, query_one, row_json, rows_json, users::{self, UserIdentity}, Client, GenericClient};
use crate::{abstracts::api::FnApi, internal::{log, runtime}, macros::js, server::{apis::register, registry}, twitch};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Map, Value};
use std::{collections::HashMap, sync::{LazyLock, Mutex, MutexGuard}, time::{Duration, SystemTime, UNIX_EPOCH}};

const REWARD_KEYS: [&str; 6] = ["follow", "sub", "gift_sub", "bits_per_100", "raid", "raid_per_viewer"];

#[derive(Clone, Debug, PartialEq)]
pub struct Currency {
    pub id: i32, pub key: String, pub name: String, pub command: Option<String>, pub enabled: bool,
    pub starting_balance: i64, pub per_message: i64, pub message_cooldown_seconds: i32, pub message_rewards_offline: bool,
    pub per_watch_interval: i64, pub watch_interval_minutes: i32, pub rewards: Value, pub allow_transfer: bool,
}

impl Currency {
    fn from_row(row: &Value) -> Self {
        let number = |key: &str| row[key].as_i64().unwrap_or(0);
        Self {
            id: number("id") as i32, key: js::to_string(&row["key"]), name: js::to_string(&row["name"]),
            command: row["command"].as_str().filter(|command| !command.is_empty()).map(str::to_owned),
            enabled: js::truthy(&row["enabled"]), starting_balance: number("starting_balance"), per_message: number("per_message"),
            message_cooldown_seconds: number("message_cooldown_seconds") as i32, message_rewards_offline: js::truthy(&row["message_rewards_offline"]),
            per_watch_interval: number("per_watch_interval"), watch_interval_minutes: number("watch_interval_minutes") as i32,
            rewards: if row["rewards"].is_object() { row["rewards"].clone() } else { json!({}) }, allow_transfer: js::truthy(&row["allow_transfer"]),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id, "key": self.key, "name": self.name, "command": self.command, "enabled": self.enabled,
            "starting_balance": self.starting_balance, "per_message": self.per_message, "message_cooldown_seconds": self.message_cooldown_seconds,
            "message_rewards_offline": self.message_rewards_offline, "per_watch_interval": self.per_watch_interval,
            "watch_interval_minutes": self.watch_interval_minutes, "rewards": self.rewards, "allow_transfer": self.allow_transfer,
        })
    }

    pub(super) fn for_events(&self) -> events::Currency { events::Currency { key: self.key.clone(), name: self.name.clone() } }
}

#[derive(Default)]
struct State {
    currencies: Vec<Currency>,
    /// The currency commands the running Twitch bot was built with.
    built_commands: String,
    /// Currency id -> when watch time was last paid (ms).
    last_watch_award: HashMap<i32, i64>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Default::default);

fn state() -> MutexGuard<'static, State> { STATE.lock().unwrap_or_else(|e| e.into_inner()) }

fn now_ms() -> i64 { SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_millis() as i64) }

pub fn is_stream_live() -> bool { twitch::data::cached_stream().is_some_and(|stream| js::truthy(&stream["id"])) }

pub fn all() -> Vec<Currency> { state().currencies.clone() }

pub fn enabled() -> Vec<Currency> { all().into_iter().filter(|currency| currency.enabled).collect() }

/// TS `findCurrency`: by key, command, name (case-insensitive) or numeric id.
pub fn find(identifier: &str) -> Option<Currency> { find_in(&state().currencies, identifier) }

fn find_in(currencies: &[Currency], identifier: &str) -> Option<Currency> {
    let value = identifier.trim().to_lowercase();
    if value.is_empty() { return None; }
    currencies.iter().find(|currency| currency.key == value || currency.command.as_deref() == Some(value.as_str()) || currency.name.to_lowercase() == value || currency.id.to_string() == value).cloned()
}

fn notify_change() { registry::notify("notify_currencies_update", json!({"currencies": all().iter().map(Currency::to_json).collect::<Vec<_>>()})); }

fn command_signature() -> String {
    enabled().iter().filter_map(|currency| currency.command.as_ref().map(|command| format!("{}:{command}", currency.id))).collect::<Vec<_>>().join(",")
}

/// TS `markCurrencyCommandsBuilt`: the Twitch commands were just built with these money systems.
pub fn mark_commands_built() { let signature = command_signature(); state().built_commands = signature; }

/// Rebuilding the commands resets their cooldowns - only done when the currency commands changed.
fn reload_twitch_commands() {
    if command_signature() == state().built_commands { return; }
    twitch::commands::rebuild();
}

/// TS `reloadCurrencies`: after a restore.
pub async fn reload() -> Result<()> {
    state().last_watch_award.clear();
    load().await?;
    reload_twitch_commands();
    Ok(())
}

/// TS `loadCurrencies`.
pub async fn load() -> Result<()> {
    if !super::is_ready() { state().currencies.clear(); return Ok(()); }
    let rows = query("SELECT * FROM currencies ORDER BY id", &[]).await?;
    state().currencies = rows.iter().map(Currency::from_row).collect();
    notify_change();
    Ok(())
}

// ---- saving ---------------------------------------------------------------------------------

/// TS `toNonNegativeInt`.
fn non_negative_int(value: Option<&Value>, field: &str, fallback: i64) -> Result<i64> {
    let Some(value) = value.filter(|value| !value.is_null() && value.as_str() != Some("")) else { return Ok(fallback) };
    let number = js::to_number(value);
    if !number.is_finite() || number < 0.0 { bail!("{field} must be a positive number"); }
    Ok(number.floor() as i64)
}

/// TS `normalizeRewards`: only the known keys with an amount above 0.
fn normalize_rewards(value: Option<&Value>) -> Result<Value> {
    let mut rewards = Map::new();
    for key in REWARD_KEYS {
        let amount = non_negative_int(value.and_then(|rewards| rewards.get(key)), &format!("rewards.{key}"), 0)?;
        if amount > 0 { rewards.insert(key.to_owned(), json!(amount)); }
    }
    Ok(Value::Object(rewards))
}

fn is_key(text: &str) -> bool { !text.is_empty() && text.len() <= 32 && text.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_') }

fn flag(data: &Value, key: &str, existing: Option<bool>, fallback: bool) -> bool { data.get(key).filter(|v| !v.is_null()).map(js::truthy).or(existing).unwrap_or(fallback) }

/// TS `saveCurrency`.
pub async fn save(data: &Value) -> Result<Currency> {
    let existing = data.get("id").filter(|v| js::truthy(v)).and_then(|id| find_in(&state().currencies, &js::to_string(id)).filter(|currency| js::to_number(id) == currency.id as f64));
    let text = |key: &str, stored: Option<&str>| data.get(key).filter(|v| !v.is_null()).map(js::to_string).or_else(|| stored.map(str::to_owned)).unwrap_or_default();
    let key = text("key", existing.as_ref().map(|c| c.key.as_str())).trim().to_lowercase();
    let name = text("name", existing.as_ref().map(|c| c.name.as_str())).trim().to_owned();
    let raw_command = match data.get("command") { None => existing.as_ref().and_then(|c| c.command.clone()).unwrap_or_default(), Some(Value::Null) => String::new(), Some(value) => js::to_string(value) };
    let command = Some(raw_command.trim().to_lowercase()).map(|command| command.strip_prefix('!').unwrap_or(&command).to_owned()).filter(|command| !command.is_empty());
    if !is_key(&key) { bail!("key may only contain a-z, 0-9 and _ (max 32 characters)"); }
    if name.is_empty() { bail!("name is required"); }
    if command.as_deref().is_some_and(|command| !is_key(command)) { bail!("command may only contain a-z, 0-9 and _ (max 32 characters)"); }

    let stored = existing.as_ref();
    let enabled = flag(data, "enabled", stored.map(|c| c.enabled), true);
    let starting_balance = non_negative_int(data.get("starting_balance"), "starting_balance", stored.map_or(0, |c| c.starting_balance))?;
    let per_message = non_negative_int(data.get("per_message"), "per_message", stored.map_or(0, |c| c.per_message))?;
    let cooldown = non_negative_int(data.get("message_cooldown_seconds"), "message_cooldown_seconds", stored.map_or(60, |c| c.message_cooldown_seconds as i64))? as i32;
    let offline = flag(data, "message_rewards_offline", stored.map(|c| c.message_rewards_offline), false);
    let per_watch = non_negative_int(data.get("per_watch_interval"), "per_watch_interval", stored.map_or(0, |c| c.per_watch_interval))?;
    let watch_minutes = non_negative_int(data.get("watch_interval_minutes"), "watch_interval_minutes", stored.map_or(10, |c| c.watch_interval_minutes as i64))?.max(1) as i32;
    let rewards = normalize_rewards(data.get("rewards").filter(|v| !v.is_null()).or(stored.map(|c| &c.rewards)))?;
    let allow_transfer = flag(data, "allow_transfer", stored.map(|c| c.allow_transfer), true);

    let saved = match &existing {
        Some(existing) => query_one("
            UPDATE currencies SET
                key = $1, name = $2, command = $3, enabled = $4, starting_balance = $5,
                per_message = $6, message_cooldown_seconds = $7, message_rewards_offline = $8,
                per_watch_interval = $9, watch_interval_minutes = $10, rewards = $11::jsonb,
                allow_transfer = $12, updated_at = now()
            WHERE id = $13
            RETURNING *", &[&key, &name, &command, &enabled, &starting_balance, &per_message, &cooldown, &offline, &per_watch, &watch_minutes, &rewards, &allow_transfer, &existing.id]).await,
        None => query_one("
            INSERT INTO currencies (
                key, name, command, enabled, starting_balance, per_message, message_cooldown_seconds,
                message_rewards_offline, per_watch_interval, watch_interval_minutes, rewards, allow_transfer
            ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11::jsonb, $12)
            RETURNING *", &[&key, &name, &command, &enabled, &starting_balance, &per_message, &cooldown, &offline, &per_watch, &watch_minutes, &rewards, &allow_transfer]).await,
    };
    let row = match saved {
        Ok(row) => row,
        Err(error) if super::is_unique_violation(&error) => bail!("a money system with this key or command already exists"),
        Err(error) => return Err(error),
    };
    load().await?;
    reload_twitch_commands();
    log::regular(&format!("saved money system {key}"));
    Ok(Currency::from_row(&row.ok_or_else(|| anyhow!("money system was not saved"))?))
}

/// TS `deleteCurrency`.
pub async fn delete(id: i32) -> Result<()> {
    query("DELETE FROM currencies WHERE id = $1", &[&id]).await?;
    state().last_watch_award.remove(&id);
    load().await?;
    reload_twitch_commands();
    Ok(())
}

// ---- balances -------------------------------------------------------------------------------

/// TS `BalanceResult`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Balance { pub success: bool, pub balance: i64, pub previous_balance: Option<i64>, pub reason: Option<&'static str>, pub target_balance: Option<i64> }

impl Balance {
    fn failed(balance: i64, reason: &'static str) -> Self { Self { balance, reason: Some(reason), ..Default::default() } }
    fn done(balance: i64, previous: i64) -> Self { Self { success: true, balance, previous_balance: Some(previous), ..Default::default() } }

    pub fn to_json(&self) -> Value {
        let mut result = Map::new();
        result.insert("success".into(), json!(self.success));
        result.insert("balance".into(), json!(self.balance));
        if let Some(previous) = self.previous_balance { result.insert("previous_balance".into(), json!(previous)); }
        if let Some(reason) = self.reason { result.insert("reason".into(), json!(reason)); }
        if let Some(target) = self.target_balance { result.insert("target_balance".into(), json!(target)); }
        Value::Object(result)
    }
}

async fn log_transaction(client: &impl GenericClient, user_id: &str, currency: &Currency, delta: i64, balance_after: i64, reason: &str) -> Result<()> {
    if delta == 0 { return Ok(()); }
    let reason: String = reason.chars().take(200).collect();
    let cause = interaction_log::cause();
    client.execute("INSERT INTO currency_transactions (user_id, currency_id, delta, balance_after, reason, interaction_uuid, transfer_id) VALUES ($1, $2, $3, $4, $5, $6, $7)",
        &[&user_id, &currency.id, &delta, &balance_after, &reason, &cause.interaction, &cause.transfer]).await?;
    Ok(())
}

/// Makes sure the balance row exists (with the starting balance).
async fn ensure_balance(client: &impl GenericClient, user_id: &str, currency: &Currency) -> Result<()> {
    client.execute("INSERT INTO balances (user_id, currency_id, balance) VALUES ($1, $2, $3) ON CONFLICT (user_id, currency_id) DO NOTHING", &[&user_id, &currency.id, &currency.starting_balance]).await?;
    Ok(())
}

/// TS `getBalance`.
pub async fn get_balance(user_id: &str, currency: &Currency) -> Result<i64> {
    let row = query_one("SELECT balance FROM balances WHERE user_id = $1 AND currency_id = $2", &[&user_id, &currency.id]).await?;
    Ok(row.and_then(|row| row["balance"].as_i64()).unwrap_or(currency.starting_balance))
}

/// `adjust_balance` on `client`; the caller fires the events after the commit.
pub async fn adjust_balance_with(client: &impl GenericClient, user: &UserIdentity, currency: &Currency, delta: i64, reason: &str) -> Result<Balance> {
    users::upsert_with(client, user, "other").await?;
    let row = row_json(client, "
        WITH previous AS (
            SELECT balance FROM balances WHERE user_id = $1 AND currency_id = $2
        )
        INSERT INTO balances (user_id, currency_id, balance)
        VALUES ($1, $2, GREATEST(0, $3::bigint + $4::bigint))
        ON CONFLICT (user_id, currency_id) DO UPDATE SET balance = GREATEST(0, balances.balance + $4::bigint)
        RETURNING balance, COALESCE((SELECT balance FROM previous), $3::bigint) AS previous", &[&user.id, &currency.id, &currency.starting_balance, &delta]).await?
        .ok_or_else(|| anyhow!("balance was not stored"))?;
    let (balance, previous) = (row["balance"].as_i64().unwrap_or(0), row["previous"].as_i64().unwrap_or(0));
    log_transaction(client, &user.id, currency, balance - previous, balance, reason).await?;
    notify::users_changed([user.id.as_str()]);
    Ok(Balance::done(balance, previous))
}

/// TS `adjustBalance`: adds (positive) or removes (negative) currency; never below 0.
pub async fn adjust_balance(user: &UserIdentity, currency: &Currency, delta: i64, reason: &str) -> Result<Balance> {
    let result = adjust_balance_with(&super::connection().await?, user, currency, delta, reason).await?;
    events::currency_changed(user.clone(), currency.for_events(), result.previous_balance.unwrap_or(result.balance), result.balance, reason);
    Ok(result)
}

/// TS `setBalance`.
pub async fn set_balance(user: &UserIdentity, currency: &Currency, value: i64, reason: &str) -> Result<Balance> {
    let amount = value.max(0);
    let mut client: Client = super::connection().await?;
    let transaction = client.transaction().await?;
    users::upsert_with(&transaction, user, "other").await?;
    ensure_balance(&transaction, &user.id, currency).await?;
    let previous = row_json(&transaction, "SELECT balance FROM balances WHERE user_id = $1 AND currency_id = $2 FOR UPDATE", &[&user.id, &currency.id]).await?
        .and_then(|row| row["balance"].as_i64()).unwrap_or(0);
    transaction.execute("UPDATE balances SET balance = $3 WHERE user_id = $1 AND currency_id = $2", &[&user.id, &currency.id, &amount]).await?;
    log_transaction(&transaction, &user.id, currency, amount - previous, amount, reason).await?;
    notify::users_changed([user.id.as_str()]);
    transaction.commit().await?;
    events::currency_changed(user.clone(), currency.for_events(), previous, amount, reason);
    Ok(Balance::done(amount, previous))
}

/// `spend_balance` on `client`: removes `amount` only when the user can afford it. No events.
pub async fn spend_balance_with(client: &impl GenericClient, user: &UserIdentity, currency: &Currency, amount: i64, reason: &str) -> Result<Balance> {
    if amount <= 0 { return Ok(Balance::failed(0, "invalid_amount")); }
    users::upsert_with(client, user, "other").await?;
    ensure_balance(client, &user.id, currency).await?;
    let rows = rows_json(client, "UPDATE balances SET balance = balance - $3 WHERE user_id = $1 AND currency_id = $2 AND balance >= $3 RETURNING balance", &[&user.id, &currency.id, &amount]).await?;
    let Some(row) = rows.first() else {
        let current = row_json(client, "SELECT balance FROM balances WHERE user_id = $1 AND currency_id = $2", &[&user.id, &currency.id]).await?;
        return Ok(Balance::failed(current.and_then(|row| row["balance"].as_i64()).unwrap_or(0), "insufficient_funds"));
    };
    let balance = row["balance"].as_i64().unwrap_or(0);
    log_transaction(client, &user.id, currency, -amount, balance, reason).await?;
    notify::users_changed([user.id.as_str()]);
    Ok(Balance::done(balance, balance + amount))
}

/// TS `spendBalance`.
pub async fn spend_balance(user: &UserIdentity, currency: &Currency, amount: i64, reason: &str) -> Result<Balance> {
    let result = spend_balance_with(&super::connection().await?, user, currency, amount, reason).await?;
    if result.success {
        events::currency_spent(user.clone(), currency.for_events(), amount, result.balance, reason);
        events::currency_changed(user.clone(), currency.for_events(), result.balance + amount, result.balance, reason);
    }
    Ok(result)
}

/// TS `transferBalance`.
pub async fn transfer_balance(from: &UserIdentity, to: &UserIdentity, currency: &Currency, amount: i64, ignore_transfer_setting: bool) -> Result<Balance> {
    interaction_log::as_transfer(transfer(from, to, currency, amount, ignore_transfer_setting)).await
}

async fn transfer(from: &UserIdentity, to: &UserIdentity, currency: &Currency, amount: i64, ignore_transfer_setting: bool) -> Result<Balance> {
    if !currency.allow_transfer && !ignore_transfer_setting { return Ok(Balance::failed(0, "transfer_disabled")); }
    if from.id == to.id { return Ok(Balance::failed(0, "same_user")); }
    if amount <= 0 { return Ok(Balance::failed(0, "invalid_amount")); }
    let mut client: Client = super::connection().await?;
    let transaction = client.transaction().await?;
    let to_name = if to.login.is_empty() { &to.id } else { &to.login };
    let from_name = if from.login.is_empty() { &from.id } else { &from.login };
    let spent = spend_balance_with(&transaction, from, currency, amount, &format!("transfer to {to_name}")).await?;
    if !spent.success { transaction.commit().await?; return Ok(spent); }
    let received = adjust_balance_with(&transaction, to, currency, amount, &format!("transfer from {from_name}")).await?;
    transaction.commit().await?;

    events::currency_transfer(from.clone(), to.clone(), currency.for_events(), amount, spent.balance, received.balance);
    events::currency_changed(from.clone(), currency.for_events(), spent.balance + amount, spent.balance, &format!("transfer to {to_name}"));
    events::currency_changed(to.clone(), currency.for_events(), received.previous_balance.unwrap_or(received.balance - amount), received.balance, &format!("transfer from {from_name}"));
    Ok(Balance { target_balance: Some(received.balance), ..spent })
}

/// TS `getTopBalances`.
pub async fn top_balances(currency: &Currency, limit: i64) -> Result<Vec<Value>> {
    query("
        SELECT u.id, u.login, u.display_name, b.balance
        FROM balances b
        JOIN users u ON u.id = b.user_id
        WHERE b.currency_id = $1
        ORDER BY b.balance DESC, u.login
        LIMIT $2", &[&currency.id, &limit.clamp(1, 100)]).await
}

// ---- automatic rewards ----------------------------------------------------------------------

/// TS `awardMessageRewards`: per chat message, at most once per cooldown.
pub async fn award_message_rewards(user_id: &str) -> Result<()> {
    let live = is_stream_live();
    for currency in enabled() {
        if currency.per_message <= 0 || (!live && !currency.message_rewards_offline) { continue; }
        let cooldown = currency.message_cooldown_seconds as f64;
        query("
            INSERT INTO balances (user_id, currency_id, balance, last_message_reward_at)
            VALUES ($1, $2, $3::bigint + $4::bigint, now())
            ON CONFLICT (user_id, currency_id) DO UPDATE
                SET balance = balances.balance + $4::bigint, last_message_reward_at = now()
                WHERE balances.last_message_reward_at IS NULL
                   OR balances.last_message_reward_at <= now() - make_interval(secs => $5)", &[&user_id, &currency.id, &currency.starting_balance, &currency.per_message, &cooldown]).await?;
    }
    notify::users_changed([user_id]);
    Ok(())
}

pub enum RewardEvent { Follow, Sub { tier: i64 }, GiftSub { tier: i64, count: i64 }, Bits { bits: i64 }, Raid { viewers: i64 } }

impl RewardEvent {
    fn name(&self) -> &'static str {
        match self { Self::Follow => "follow", Self::Sub { .. } => "sub", Self::GiftSub { .. } => "gift_sub", Self::Bits { .. } => "bits", Self::Raid { .. } => "raid" }
    }
}

fn reward_amount(currency: &Currency, event: &RewardEvent) -> i64 {
    let reward = |key: &str| currency.rewards.get(key).and_then(|value| value.as_i64().or_else(|| value.as_f64().map(|v| v as i64))).unwrap_or(0);
    let tier = |tier: i64| if tier == 0 { 1 } else { tier }.clamp(1, 3);
    match event {
        RewardEvent::Follow => reward("follow"),
        RewardEvent::Sub { tier: value } => reward("sub") * tier(*value),
        RewardEvent::GiftSub { tier: value, count } => reward("gift_sub") * tier(*value) * (*count).max(1),
        RewardEvent::Bits { bits } => reward("bits_per_100") * (*bits).max(0) / 100,
        RewardEvent::Raid { viewers } => reward("raid") + reward("raid_per_viewer") * (*viewers).max(0),
    }
}

/// TS `awardEventRewards`. Never fails - Twitch event handling must go on while the database is down.
pub async fn award_event_rewards(user: UserIdentity, event: RewardEvent) {
    if !super::is_ready() || user.id.is_empty() { return; }
    let rewarded: Vec<(Currency, i64)> = enabled().into_iter().map(|currency| { let amount = reward_amount(&currency, &event); (currency, amount) }).filter(|(_, amount)| *amount > 0).collect();
    if rewarded.is_empty() { return; }
    let name = if user.login.is_empty() { &user.id } else { &user.login };
    // The user is stored first, so event_user_new reports where they came from.
    if let Err(error) = users::upsert(&user, "twitch_event").await {
        log::warn(&format!("failed to store user {name} for {} reward", event.name()));
        log::warn(&format!("{error:#}"));
        return;
    }
    for (currency, amount) in rewarded {
        match adjust_balance(&user, &currency, amount, &format!("{} reward", event.name())).await {
            Ok(result) => {
                events::currency_reward(user.clone(), currency.for_events(), event.name(), amount, result.balance);
                log::regular(&format!("{}: +{amount} for {name} ({})", currency.key, event.name()));
            }
            Err(error) => { log::warn(&format!("failed to award {} for {}", currency.key, event.name())); log::warn(&format!("{error:#}")); }
        }
    }
}

/// `void awardEventRewards(...)`: pays in its own task, the Twitch event goes on.
pub fn spawn_award(user: UserIdentity, event: RewardEvent) { runtime::spawn(award_event_rewards(user, event)); }

/// The user of an event object: `{prefix}Id`, `{prefix}Name`, `{prefix}DisplayName`.
pub fn event_user(object: &Value, prefix: &str) -> UserIdentity {
    let text = |suffix: &str| object.get(format!("{prefix}{suffix}")).filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default();
    UserIdentity { id: text("Id"), login: text("Name"), display_name: text("DisplayName") }
}

/// TS `parseSubTier`: Twitch sends `prime`, 1000, 2000 or 3000.
pub fn parse_sub_tier(plan: &Value) -> i64 {
    let value = if plan.is_null() { String::new() } else { js::to_string(plan).to_lowercase() };
    if value == "prime" { return 1; }
    // `parseInt`: the leading digits.
    let digits: String = value.trim_start().chars().enumerate().take_while(|(index, c)| c.is_ascii_digit() || (*index == 0 && (*c == '-' || *c == '+'))).map(|(_, c)| c).collect();
    let Ok(number) = digits.parse::<i64>() else { return 1 };
    if number >= 1000 { (number as f64 / 1000.0).round() as i64 } else { number }
}

/// TS `awardWatchTime`: pays the viewers of the chatter list once per interval of each currency.
pub async fn award_watch_time(now: i64) {
    if !super::is_ready() { return; }
    if !is_stream_live() {
        // Start counting again from the next stream start.
        state().last_watch_award.clear();
        return;
    }
    let due: Vec<Currency> = {
        let mut state = state();
        let currencies: Vec<Currency> = state.currencies.iter().filter(|currency| currency.enabled && currency.per_watch_interval > 0).cloned().collect();
        currencies.into_iter().filter(|currency| match state.last_watch_award.get(&currency.id) {
            None => { state.last_watch_award.insert(currency.id, now); false }
            Some(last) => now - last >= currency.watch_interval_minutes as i64 * 60_000,
        }).collect()
    };
    if due.is_empty() { return; }
    let list = twitch::user_list::payload();
    let client = twitch::client();
    // The streamer group is the broadcaster itself.
    let viewers: Vec<UserIdentity> = ["moderator", "vips", "normal"].iter().flat_map(|group| list[*group].as_array().cloned().unwrap_or_default())
        .map(|viewer| UserIdentity::from_value(&viewer)).filter(|viewer| !viewer.id.is_empty() && !client.as_ref().is_some_and(|client| client.is_own_auth_user_id(&viewer.id))).collect();
    for currency in &due { state().last_watch_award.insert(currency.id, now); }
    if viewers.is_empty() { return; }
    match pay_watch_time(&due, &viewers).await {
        Ok(new_users) => {
            for id in new_users { if let Some(viewer) = viewers.iter().find(|viewer| viewer.id == id) { events::user_new(viewer.clone(), "watch_time"); } }
            notify::users_changed(viewers.iter().map(|viewer| viewer.id.as_str()));
            log::regular(&format!("watch time rewards: {} for {} viewer(s)", due.iter().map(|c| format!("{} +{}", c.key, c.per_watch_interval)).collect::<Vec<_>>().join(", "), viewers.len()));
        }
        Err(error) => { log::warn("failed to award watch time rewards"); log::warn(&format!("{error:#}")); }
    }
}

/// One transaction for all viewers; the ids of the users that were new.
async fn pay_watch_time(due: &[Currency], viewers: &[UserIdentity]) -> Result<Vec<String>> {
    let mut client: Client = super::connection().await?;
    let transaction = client.transaction().await?;
    let ids: Vec<String> = viewers.iter().map(|viewer| viewer.id.clone()).collect();
    let logins: Vec<String> = viewers.iter().map(|viewer| viewer.login.clone()).collect();
    let names: Vec<String> = viewers.iter().map(|viewer| if viewer.display_name.is_empty() { viewer.login.clone() } else { viewer.display_name.clone() }).collect();
    let upserted = rows_json(&transaction, "
        INSERT INTO users (id, login, display_name)
        SELECT * FROM unnest($1::text[], $2::text[], $3::text[])
        ON CONFLICT (id) DO UPDATE
            SET login = EXCLUDED.login, display_name = EXCLUDED.display_name, updated_at = now()
        RETURNING id, (xmax = 0) AS inserted", &[&ids, &logins, &names]).await?;
    for currency in due {
        transaction.execute("
            INSERT INTO balances (user_id, currency_id, balance)
            SELECT id, $2::int, $3::bigint + $4::bigint FROM unnest($1::text[]) AS id
            ON CONFLICT (user_id, currency_id) DO UPDATE SET balance = balances.balance + $4::bigint", &[&ids, &currency.id, &currency.starting_balance, &currency.per_watch_interval]).await?;
    }
    transaction.commit().await?;
    Ok(upserted.iter().filter(|row| row["inserted"] == json!(true)).filter_map(|row| row["id"].as_str().map(str::to_owned)).collect())
}

/// TS `initCurrencies`: loads the money systems whenever the database connects, and pays watch time every minute.
pub fn init() {
    super::macro_task::register_task();
    notify_change(); // the list is empty until the database is there, but panels get it from the start
    super::on_ready(|| Box::pin(async {
        if let Err(error) = load().await { log::warn(&format!("failed to load money systems: {error:#}")); }
        reload_twitch_commands();
    }));
    runtime::spawn(async {
        let mut ticker = tokio::time::interval(Duration::from_secs(60));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop { ticker.tick().await; award_watch_time(now_ms()).await; }
    });
}

// ---- command costs --------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct CommandCost { pub currency: String, pub amount: i64 }

#[derive(Clone, Debug, PartialEq)]
pub struct ChargedCost { pub currency: String, pub currency_name: String, pub amount: i64, pub balance: i64 }

impl ChargedCost {
    pub fn to_json(&self) -> Value { json!({"currency": self.currency, "currency_name": self.currency_name, "amount": self.amount, "balance": self.balance}) }
}

pub enum CommandCostResult { Charged(Vec<ChargedCost>), Failed { reason: &'static str, cost: Option<ChargedCost> } }

/// TS `normalizeCommandCosts`: `costs: [{currency, amount}]` or one `cost: {currency, amount}`; the same currency is summed.
pub fn normalize_command_costs(value: &Value) -> Vec<CommandCost> {
    let list: Vec<&Value> = match value { Value::Array(list) => list.iter().collect(), Value::Object(_) => vec![value], _ => Vec::new() };
    let mut merged: Vec<CommandCost> = Vec::new();
    for entry in list {
        let currency = entry.get("currency").filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default().trim().to_lowercase();
        let amount = js::to_number(&entry.get("amount").filter(|v| !v.is_null()).cloned().unwrap_or(json!(0)));
        if currency.is_empty() || !amount.is_finite() || amount.trunc() <= 0.0 { continue; }
        match merged.iter_mut().find(|cost| cost.currency == currency) { Some(cost) => cost.amount += amount.trunc() as i64, None => merged.push(CommandCost { currency, amount: amount.trunc() as i64 }) }
    }
    merged
}

/// TS `chargeCommandCosts`: every cost or nothing. Disabled money systems are free.
pub async fn charge_command_costs(user: &UserIdentity, costs: &[CommandCost], reason: &str) -> Result<CommandCostResult> {
    let mut resolved: Vec<(Currency, i64)> = Vec::new();
    for cost in costs {
        let Some(currency) = find(&cost.currency) else { return Ok(CommandCostResult::Failed { reason: "unknown_currency", cost: None }) };
        if currency.enabled { resolved.push((currency, cost.amount)); }
    }
    if resolved.is_empty() { return Ok(CommandCostResult::Charged(Vec::new())); }
    if !super::is_ready() { return Ok(CommandCostResult::Failed { reason: "database_unavailable", cost: None }); }
    let mut client: Client = super::connection().await?;
    let transaction = client.transaction().await?;
    let mut charged = Vec::new();
    for (currency, amount) in &resolved {
        let spent = spend_balance_with(&transaction, user, currency, *amount, reason).await?;
        let entry = ChargedCost { currency: currency.key.clone(), currency_name: currency.name.clone(), amount: *amount, balance: spent.balance };
        // Dropping the transaction rolls back the costs already taken.
        if !spent.success { return Ok(CommandCostResult::Failed { reason: "insufficient_funds", cost: Some(entry) }); }
        charged.push(entry);
    }
    transaction.commit().await?;
    // Events only after the commit - a rolled back payment never happened.
    for cost in &charged {
        let Some(currency) = find(&cost.currency) else { continue };
        events::currency_spent(user.clone(), currency.for_events(), cost.amount, cost.balance, reason);
        events::currency_changed(user.clone(), currency.for_events(), cost.balance + cost.amount, cost.balance, reason);
    }
    Ok(CommandCostResult::Charged(charged))
}

pub fn register_apis() -> Result<(), String> {
    register(FnApi::get("currencies/list", "currencies_list", |_| async move { json!({"currencies": all().iter().map(Currency::to_json).collect::<Vec<_>>()}) }))?;
    register(FnApi::post("currencies/save", "currencies_save", |data| async move {
        let input = data.get("currency").filter(|v| js::truthy(v)).unwrap_or(&data);
        match save(input).await { Ok(currency) => json!({"status": "okay", "currency": currency.to_json()}), Err(error) => super::api_error(&error, "failed to save money system") }
    }))?;
    register(FnApi::post("currencies/delete", "currencies_delete", |data| async move {
        let id = js::to_number(data.get("id").unwrap_or(&Value::Null));
        if id.is_nan() { return super::api_error(&anyhow!("invalid money system id"), "failed to delete money system"); }
        match delete(id as i32).await { Ok(()) => json!({"status": "okay"}), Err(error) => super::api_error(&error, "failed to delete money system") }
    }))?;
    register(FnApi::post("currencies/top", "currencies_top", |data| async move {
        let Some(currency) = find(&data.get("currency").filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default()) else { return json!({"error": "unknown money system"}) };
        let limit = Some(js::to_number(data.get("limit").unwrap_or(&Value::Null))).filter(|limit| *limit != 0.0 && !limit.is_nan()).unwrap_or(10.0) as i64;
        match top_balances(&currency, limit).await { Ok(top) => json!({"currency": currency.key, "top": top}), Err(error) => super::api_error(&error, "failed to load leaderboard") }
    }))?;
    register(FnApi::post("users/balance", "users_balance", |data| async move {
        let result: Result<Value> = async {
            let Some(currency) = find(&data.get("currency").filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default()) else { return Ok(json!({"error": "unknown money system"})) };
            let id = data.get("id").filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default();
            let Some(detail) = users::detail(&id).await? else { return Ok(json!({"error": "user not found"})) };
            let amount = js::to_number(data.get("amount").unwrap_or(&Value::Null)).trunc();
            if !amount.is_finite() || amount < 0.0 { return Ok(json!({"error": "amount must be a positive number"})); }
            let amount = amount as i64;
            let user = UserIdentity::from_value(&detail["user"]);
            match data["method"].as_str() {
                Some("add") => { adjust_balance(&user, &currency, amount, "admin panel").await?; }
                Some("remove") => { adjust_balance(&user, &currency, -amount, "admin panel").await?; }
                Some("set") => { set_balance(&user, &currency, amount, "admin panel").await?; }
                _ => return Ok(json!({"error": "method must be add, remove or set"})),
            }
            Ok(users::detail(&user.id).await?.unwrap_or(Value::Null))
        }.await;
        result.unwrap_or_else(|error| super::api_error(&error, "failed to change balance"))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn currency(extra: Value) -> Currency {
        let mut row = json!({"id": 1, "key": "coins", "name": "Coins", "command": "coins", "enabled": true, "starting_balance": 5, "per_message": 1,
            "message_cooldown_seconds": 60, "message_rewards_offline": false, "per_watch_interval": 0, "watch_interval_minutes": 10, "rewards": {}, "allow_transfer": true});
        for (key, value) in extra.as_object().unwrap() { row[key] = value.clone(); }
        Currency::from_row(&row)
    }

    #[test]
    fn currencies_are_found_by_key_command_name_or_id() {
        let list = vec![currency(json!({})), currency(json!({"id": 2, "key": "gems", "name": "Shiny Gems", "command": null}))];
        assert_eq!((find_in(&list, "COINS").map(|c| c.id), find_in(&list, " shiny gems ").map(|c| c.id), find_in(&list, "2").map(|c| c.id), find_in(&list, "!coins")), (Some(1), Some(2), Some(2), None));
        assert_eq!(find_in(&list, ""), None);
    }

    #[test]
    fn rewards_scale_with_tier_bits_and_viewers() {
        let rich = currency(json!({"rewards": {"follow": 10, "sub": 100, "gift_sub": 50, "bits_per_100": 20, "raid": 5, "raid_per_viewer": 2}}));
        assert_eq!(reward_amount(&rich, &RewardEvent::Follow), 10);
        assert_eq!(reward_amount(&rich, &RewardEvent::Sub { tier: 3 }), 300);
        assert_eq!(reward_amount(&rich, &RewardEvent::Sub { tier: 9 }), 300);
        assert_eq!(reward_amount(&rich, &RewardEvent::Sub { tier: 0 }), 100);
        assert_eq!(reward_amount(&rich, &RewardEvent::GiftSub { tier: 2, count: 0 }), 100);
        assert_eq!(reward_amount(&rich, &RewardEvent::Bits { bits: 250 }), 50);
        assert_eq!(reward_amount(&rich, &RewardEvent::Raid { viewers: 10 }), 25);
        assert_eq!(reward_amount(&currency(json!({})), &RewardEvent::Follow), 0);
    }

    #[test]
    fn sub_plans_become_tiers() {
        assert_eq!((parse_sub_tier(&json!("1000")), parse_sub_tier(&json!("2000")), parse_sub_tier(&json!("Prime")), parse_sub_tier(&json!("3")), parse_sub_tier(&json!("x")), parse_sub_tier(&Value::Null)), (1, 2, 1, 3, 1, 1));
    }

    #[test]
    fn numbers_must_not_be_negative() {
        assert_eq!(non_negative_int(None, "x", 7).unwrap(), 7);
        assert_eq!(non_negative_int(Some(&json!("")), "x", 7).unwrap(), 7);
        assert_eq!(non_negative_int(Some(&json!("4.9")), "x", 7).unwrap(), 4);
        assert_eq!(non_negative_int(Some(&json!(-1)), "per_message", 7).unwrap_err().to_string(), "per_message must be a positive number");
        assert_eq!(normalize_rewards(Some(&json!({"follow": 3, "sub": 0, "x": 5}))).unwrap(), json!({"follow": 3}));
    }

    #[test]
    fn keys_are_lowercase_words() {
        assert!(is_key("coins_2") && !is_key("Coins") && !is_key("") && !is_key(&"a".repeat(33)) && !is_key("a-b"));
    }

    #[test]
    fn command_costs_are_merged_per_currency() {
        let costs = normalize_command_costs(&json!([{"currency": "Coins", "amount": 5}, {"currency": "coins", "amount": "3"}, {"currency": "gems", "amount": 0}, {"amount": 2}]));
        assert_eq!(costs, vec![CommandCost { currency: "coins".into(), amount: 8 }]);
        assert_eq!(normalize_command_costs(&json!({"currency": "gems", "amount": 2.9})), vec![CommandCost { currency: "gems".into(), amount: 2 }]);
        assert!(normalize_command_costs(&Value::Null).is_empty());
    }

    #[test]
    fn balance_results_have_the_ts_shape() {
        assert_eq!(Balance::done(8, 5).to_json(), json!({"success": true, "balance": 8, "previous_balance": 5}));
        assert_eq!(Balance::failed(0, "same_user").to_json(), json!({"success": false, "balance": 0, "reason": "same_user"}));
    }

    #[test]
    fn currencies_serialize_in_the_ts_order() {
        let keys: Vec<String> = currency(json!({})).to_json().as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["id", "key", "name", "command", "enabled", "starting_balance", "per_message", "message_cooldown_seconds", "message_rewards_offline", "per_watch_interval", "watch_interval_minutes", "rewards", "allow_transfer"]);
    }
}
