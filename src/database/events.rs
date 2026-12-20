//! Configured events for the user database and money systems (TS DatabaseEventHelper):
//!
//!   event_user_new              user stored for the first time (source: chat, watch_time, twitch_event, lookup, admin)
//!   event_user_first_message    first chat message of a user in the current stream
//!   event_currency_changed      any balance change (not per-message / watch-time rewards)
//!   event_currency_spent        currency spent (command costs, macro "spend")
//!   event_currency_transfer     currency given from one user to another
//!   event_currency_reward       reward for a Twitch event (follow, sub, bits, ...)
//!
//! The events never block or break the database operation that caused them: they run in their own task.
use super::{query_one, users::UserIdentity};
use crate::{internal::{log, runtime}, twitch::events::trigger_configured_event};
use serde_json::{json, Map, Value};

tokio::task_local! {
    /// Currency changes made by a macro that a currency event started must not start currency
    /// events again, otherwise "on change -> add" loops forever.
    static SILENT: bool;
}

/// TS `runWithoutCurrencyEvents`.
pub async fn without_currency_events<T>(work: impl std::future::Future<Output = T>) -> T { SILENT.scope(true, work).await }

/// Checked where the change is made (before anything is spawned), so the scope still applies.
fn silenced() -> bool { SILENT.try_with(|silent| *silent).unwrap_or(false) }

#[derive(Clone)]
pub struct Currency { pub key: String, pub name: String }

/// The names of a user; stored ones fill in what is missing.
async fn with_names(user: &UserIdentity) -> UserIdentity {
    if !user.login.is_empty() && !user.display_name.is_empty() { return user.clone(); }
    let stored = query_one("SELECT login, display_name FROM users WHERE id = $1", &[&user.id]).await.ok().flatten();
    let stored = |key: &str| stored.as_ref().and_then(|row| row[key].as_str()).unwrap_or_default().to_owned();
    let login = if user.login.is_empty() { stored("login") } else { user.login.clone() };
    let display_name = [&user.display_name, &stored("display_name"), &user.login, &stored("login")].into_iter().find(|name| !name.is_empty()).cloned().unwrap_or_default();
    UserIdentity { id: user.id.clone(), login, display_name }
}

fn user_variables(user: &UserIdentity, prefix: &str) -> Map<String, Value> {
    let mut variables = Map::new();
    variables.insert(format!("{prefix}Id"), json!(user.id));
    variables.insert(format!("{prefix}Name"), json!(user.login));
    variables.insert(format!("{prefix}DisplayName"), json!(user.display_name));
    variables
}

fn currency_variables(currency: &Currency) -> Map<String, Value> {
    let mut variables = Map::new();
    variables.insert("currency".into(), json!(currency.key));
    variables.insert("currencyName".into(), json!(currency.name));
    variables.insert("currencyEvent".into(), json!(true));
    variables
}

fn fire(config_name: &'static str, variables: Map<String, Value>, label: String) {
    let mut payload = variables.clone();
    payload.insert("event".into(), Value::Object(variables));
    runtime::spawn(async move {
        log::debug(&format!("database event {config_name}"));
        trigger_configured_event(config_name, payload, Some(label)).await;
    });
}

fn label(user: &UserIdentity) -> String { if user.display_name.is_empty() { user.id.clone() } else { user.display_name.clone() } }

/// Merges the variable maps in order; later ones win.
fn merged(parts: impl IntoIterator<Item = Map<String, Value>>) -> Map<String, Value> { parts.into_iter().flatten().collect() }

pub fn user_new(user: UserIdentity, source: &str) {
    let source = source.to_owned();
    runtime::spawn(async move {
        let named = with_names(&user).await;
        fire("event_user_new", merged([user_variables(&named, "user"), object(json!({"source": source}))]), format!("New user: {}", label(&named)));
    });
}

pub struct FirstMessage { pub message_id: String, pub message_text: String, pub message_count: i64, pub is_new_user: bool }

pub fn user_first_message(user: UserIdentity, data: FirstMessage) {
    runtime::spawn(async move {
        let named = with_names(&user).await;
        let extra = object(json!({"messageId": data.message_id, "messageText": data.message_text, "messageCount": data.message_count, "isNewUser": data.is_new_user}));
        fire("event_user_first_message", merged([user_variables(&named, "user"), extra]), format!("First message: {}", label(&named)));
    });
}

fn object(value: Value) -> Map<String, Value> { value.as_object().cloned().unwrap_or_default() }

pub fn currency_changed(user: UserIdentity, currency: Currency, previous: i64, balance: i64, reason: &str) {
    if silenced() || previous == balance { return; }
    let reason = reason.to_owned();
    runtime::spawn(async move {
        let named = with_names(&user).await;
        let extra = object(json!({"amount": balance - previous, "balance": balance, "previousBalance": previous, "reason": reason}));
        fire("event_currency_changed", merged([user_variables(&named, "user"), currency_variables(&currency), extra]), format!("{}: {}", currency.name, label(&named)));
    });
}

pub fn currency_spent(user: UserIdentity, currency: Currency, amount: i64, balance: i64, reason: &str) {
    if silenced() || amount <= 0 { return; }
    let reason = reason.to_owned();
    runtime::spawn(async move {
        let named = with_names(&user).await;
        let extra = object(json!({"amount": amount, "balance": balance, "previousBalance": balance + amount, "reason": reason}));
        fire("event_currency_spent", merged([user_variables(&named, "user"), currency_variables(&currency), extra]), format!("{} spent: {}", currency.name, label(&named)));
    });
}

pub fn currency_transfer(from: UserIdentity, to: UserIdentity, currency: Currency, amount: i64, from_balance: i64, to_balance: i64) {
    if silenced() || amount <= 0 { return; }
    runtime::spawn(async move {
        let (from, to) = (with_names(&from).await, with_names(&to).await);
        // The sender is the "user" of the event (like for Twitch gift events).
        let extra = object(json!({"amount": amount, "fromBalance": from_balance, "toBalance": to_balance}));
        let variables = merged([user_variables(&from, "user"), user_variables(&from, "from"), user_variables(&to, "to"), currency_variables(&currency), extra]);
        fire("event_currency_transfer", variables, format!("{}: {} -> {}", currency.name, from.display_name, to.display_name));
    });
}

pub fn currency_reward(user: UserIdentity, currency: Currency, reward_type: &str, amount: i64, balance: i64) {
    if silenced() || amount <= 0 { return; }
    let reward_type = reward_type.to_owned();
    runtime::spawn(async move {
        let named = with_names(&user).await;
        let extra = object(json!({"rewardType": reward_type, "amount": amount, "balance": balance}));
        fire("event_currency_reward", merged([user_variables(&named, "user"), currency_variables(&currency), extra]), format!("{} reward: {}", currency.name, label(&named)));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_macro_scope_silences_currency_events() {
        assert!(!silenced());
        assert!(without_currency_events(async { silenced() }).await);
        // spawned work does not inherit the scope, so events must be decided before spawning
        assert!(!without_currency_events(async { tokio::spawn(async { silenced() }).await.unwrap() }).await);
    }

    #[test]
    fn variables_use_the_prefix() {
        let user = UserIdentity { id: "1".into(), login: "bob".into(), display_name: "Bob".into() };
        assert_eq!(Value::Object(user_variables(&user, "from")), json!({"fromId": "1", "fromName": "bob", "fromDisplayName": "Bob"}));
    }
}
