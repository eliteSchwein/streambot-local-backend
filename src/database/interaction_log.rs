//! The interaction log: what ran for whom, the money it moved and the variables it changed, and taking
//! a money change back.
//! Chat message and watch time rewards are not in it, they are never stored as transactions.
use super::{currencies, events, notify, query, rows_json, users::UserIdentity, Client};
use crate::{abstracts::{api::FnApi, macro_task::Variables}, interactions::queue::Interaction, internal::{log, runtime}, macros::js, server::{apis::register, registry}, variables};
use anyhow::{bail, Result};
use serde_json::{json, Map, Value};
use std::{collections::HashMap, future::Future};

/// Older interactions and variable changes are forgotten; money changes stay.
const KEEP_DAYS: i32 = 90;
/// Longer values are cut in the log.
const MAX_VALUE: usize = 2_000;

// ---- what caused a money change -------------------------------------------------------------

#[derive(Clone, Default)]
pub(super) struct Cause { pub interaction: Option<String>, pub transfer: Option<String> }

tokio::task_local! { static CAUSE: Cause; }

/// The cause of the money changes made right now; empty outside of the scopes below.
pub(super) fn cause() -> Cause { CAUSE.try_with(Clone::clone).unwrap_or_default() }

/// Money changes of `work` belong to this interaction.
pub async fn caused_by<T>(interaction: Option<String>, work: impl Future<Output = T>) -> T {
    CAUSE.scope(Cause { interaction, ..Default::default() }, work).await
}

/// Money changes of `work` are the two sides of one transfer.
pub(super) async fn as_transfer<T>(work: impl Future<Output = T>) -> T {
    CAUSE.scope(Cause { transfer: Some(format!("transfer_{}", uuid::Uuid::new_v4())), ..cause() }, work).await
}

// ---- writing --------------------------------------------------------------------------------

/// Stores an interaction that is over. The queue never waits for it.
pub fn record(interaction: Interaction) {
    if !super::is_ready() { return; }
    runtime::spawn(async move {
        if let Err(error) = store(&interaction).await { return log::warn(&format!("storing interaction {} failed: {}", interaction.name, super::error_message(&error))); }
        registry::notify("notify_interaction_log_update", json!({"uuid": interaction.uuid}));
    });
}

async fn store(interaction: &Interaction) -> Result<()> {
    let text = |value: Value| js::to_string(&value);
    let (source, state) = (text(json!(interaction.source)), text(json!(interaction.state)));
    let user = interaction.user.as_deref().cloned().unwrap_or_default();
    let user_id = Some(&user.id).filter(|id| !id.is_empty());
    let user_name = if user.display_name.is_empty() { &user.login } else { &user.display_name };
    let error: Option<String> = interaction.error.as_ref().map(|error| error.chars().take(500).collect());
    let client = super::connection().await?;
    client.execute("
        INSERT INTO interaction_log (uuid, name, source, state, user_id, user_name, error, created_at, finished_at)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8::text::timestamptz, $9::text::timestamptz)
        ON CONFLICT (uuid) DO UPDATE SET state = EXCLUDED.state, error = EXCLUDED.error, finished_at = EXCLUDED.finished_at",
        &[&interaction.uuid, &interaction.name, &source, &state, &user_id, user_name, &error, &interaction.created_at, &interaction.finished_at]).await?;
    client.execute("DELETE FROM interaction_log WHERE created_at < now() - make_interval(days => $1)", &[&KEEP_DAYS]).await?;
    Ok(())
}

/// Runs `change`, which sets or deletes the variable `key`, and logs what became of it. Automatic writes
/// (auto macros, poll results) do not come through here: they would bury everything else.
pub async fn track_variable(key: &str, reason: &str, interaction: Option<String>, change: impl Future<Output = Result<()>>) -> Result<()> {
    if !super::is_ready() { return change.await; }
    let old = variables::get(key).await;
    change.await?;
    let new = variables::get(key).await;
    if old == new { return Ok(()); }
    let (key, reason, created_at) = (key.to_owned(), reason.to_owned(), chrono::Utc::now());
    runtime::spawn(async move {
        let stored: Result<()> = async {
            let client = super::connection().await?;
            client.execute("INSERT INTO variable_changes (key, old_value, new_value, reason, interaction_uuid, created_at) VALUES ($1, $2, $3, $4, $5, $6)",
                &[&key, &old.map(shortened), &new.map(shortened), &reason, &interaction, &created_at]).await?;
            client.execute("DELETE FROM variable_changes WHERE created_at < now() - make_interval(days => $1)", &[&KEEP_DAYS]).await?;
            Ok(())
        }.await;
        match stored {
            Ok(()) => registry::notify("notify_interaction_log_update", json!({"uuid": interaction})),
            Err(error) => log::warn(&format!("logging the change of variable {key} failed: {}", super::error_message(&error))),
        }
    });
    Ok(())
}

fn shortened(value: Value) -> Value {
    let text = js::to_string(&value);
    let text = if value.is_object() || value.is_array() { value.to_string() } else { text };
    if text.chars().count() <= MAX_VALUE { return value; }
    json!(format!("{}…", text.chars().take(MAX_VALUE).collect::<String>()))
}

// ---- reading --------------------------------------------------------------------------------

/// Changes of one interaction or transfer are one entry; any other change is its own. A revert has the
/// interaction and transfer of the change it takes back, so it lands in the same entry.
const ENTRY_KEY: &str = "COALESCE(t.interaction_uuid, t.transfer_id, 'transaction_' || COALESCE(t.reverts, t.id))";
const VARIABLE_KEY: &str = "COALESCE(v.interaction_uuid, 'variable_' || v.id)";

/// Newest first: `{entries: [{key, name, source, state, ..., transactions, variables}], more}`. Changes without
/// a stored interaction (admin panel, Twitch reward, ...) are an entry with the source `money` or `variable`.
pub async fn list(data: &Value) -> Result<Value> {
    let number = |key: &str, fallback: i64| data[key].as_f64().map_or(fallback, |number| number as i64);
    let (limit, offset) = (number("limit", 25).clamp(1, 100), number("offset", 0).max(0));
    let search = data["search"].as_str().unwrap_or_default().trim().to_lowercase();
    let flag = |key: &str| data.get(key).is_some_and(js::truthy);
    let (only_money, only_variables) = (flag("only_money"), flag("only_variables"));
    let mut entries = query(&format!("
        WITH changes AS (
            SELECT {ENTRY_KEY} AS key, t.created_at, lower(t.reason || ' ' || u.login || ' ' || u.display_name) AS text, true AS money
            FROM currency_transactions t JOIN users u ON u.id = t.user_id
            UNION ALL
            SELECT {VARIABLE_KEY}, v.created_at, lower(v.key || ' ' || v.reason), false FROM variable_changes v
        ), entries AS (
            SELECT uuid AS key, name, source, state, user_id, user_name, error, created_at, finished_at FROM interaction_log
            UNION ALL
            SELECT key, '', CASE WHEN bool_or(money) THEN 'money' ELSE 'variable' END, 'finished', NULL, '', NULL, min(created_at), NULL FROM changes
            WHERE key NOT IN (SELECT uuid FROM interaction_log) GROUP BY key
        )
        SELECT * FROM entries
        WHERE (NOT $1 OR key IN (SELECT key FROM changes WHERE money))
          AND (NOT $5 OR key IN (SELECT key FROM changes WHERE NOT money))
          AND ($2 = '' OR strpos(lower(name || ' ' || user_name), $2) > 0 OR key IN (SELECT key FROM changes WHERE strpos(text, $2) > 0))
        ORDER BY created_at DESC, key DESC
        LIMIT $3 OFFSET $4"), &[&only_money, &search, &(limit + 1), &offset, &only_variables]).await?;
    let more = entries.len() as i64 > limit;
    entries.truncate(limit as usize);

    let keys: Vec<String> = entries.iter().map(|entry| js::to_string(&entry["key"])).collect();
    let mut changes: HashMap<String, Vec<Value>> = HashMap::new();
    for mut change in query(&format!("
        SELECT {ENTRY_KEY} AS key, t.id, t.user_id, u.login, u.display_name, c.key AS currency, c.name AS currency_name,
               t.delta, t.balance_after, t.reason, t.created_at, t.transfer_id, t.reverts, r.id AS reverted_by
        FROM currency_transactions t
        JOIN users u ON u.id = t.user_id
        JOIN currencies c ON c.id = t.currency_id
        LEFT JOIN currency_transactions r ON r.reverts = t.id
        WHERE {ENTRY_KEY} = ANY($1)
        ORDER BY t.id"), &[&keys]).await? {
        let key = change.as_object_mut().and_then(|change| change.shift_remove("key")).unwrap_or_default();
        changes.entry(js::to_string(&key)).or_default().push(change);
    }
    let mut variables: HashMap<String, Vec<Value>> = HashMap::new();
    for mut change in query(&format!("
        SELECT {VARIABLE_KEY} AS entry, v.id, v.key, v.old_value, v.new_value, v.reason, v.created_at
        FROM variable_changes v WHERE {VARIABLE_KEY} = ANY($1) ORDER BY v.created_at, v.id"), &[&keys]).await? {
        let entry = change.as_object_mut().and_then(|change| change.shift_remove("entry")).unwrap_or_default();
        variables.entry(js::to_string(&entry)).or_default().push(change);
    }
    for (entry, key) in entries.iter_mut().zip(&keys) {
        entry["transactions"] = json!(changes.remove(key).unwrap_or_default());
        entry["variables"] = json!(variables.remove(key).unwrap_or_default());
    }
    Ok(json!({"entries": entries, "more": more}))
}

// ---- taking a change back -------------------------------------------------------------------

/// The user no longer has what has to be taken back.
#[derive(Debug, PartialEq)]
struct Shortage { index: usize, available: i64, needed: i64 }

/// How much each balance changes to take back `(delta, current balance)`: one change, or both sides of a
/// transfer. The opposite is booked instead of the old balance, so everything that happened since stays.
/// `partial` takes what is left; the other side of a transfer then gets only that, no money appears.
fn plan(changes: &[(i64, i64)], partial: bool) -> std::result::Result<Vec<i64>, Shortage> {
    let mut taken = None;
    for (index, (delta, balance)) in changes.iter().enumerate().filter(|(_, (delta, _))| *delta > 0) {
        if balance < delta && (!partial || *balance <= 0) { return Err(Shortage { index, available: *balance, needed: *delta }); }
        taken = Some(*balance.min(delta));
    }
    Ok(changes.iter().map(|(delta, balance)| if *delta > 0 { -balance.min(delta) } else { taken.map_or(-delta, |taken| taken.min(-delta)) }).collect())
}

/// `{status: "okay", changes}`, or `{status: "insufficient_funds", ...}` and nothing changed.
pub async fn revert(id: i64, partial: bool) -> Result<Value> {
    let mut client: Client = super::connection().await?;
    let transaction = client.transaction().await?;
    // The locks make a second revert of the same change wait, and then see the first one.
    let rows = rows_json(&transaction, "
        SELECT t.*, u.login, u.display_name, c.key, c.name
        FROM currency_transactions t JOIN users u ON u.id = t.user_id JOIN currencies c ON c.id = t.currency_id
        WHERE t.id = $1 OR (t.reverts IS NULL AND t.transfer_id = (SELECT transfer_id FROM currency_transactions WHERE id = $1))
        ORDER BY t.user_id, t.id FOR UPDATE OF t", &[&id]).await?;
    let Some(requested) = rows.iter().find(|row| row["id"] == json!(id)) else { bail!("this money change does not exist") };
    if !requested["reverts"].is_null() { bail!("a revert cannot be reverted"); }
    let ids: Vec<i64> = rows.iter().filter_map(|row| row["id"].as_i64()).collect();
    if !rows_json(&transaction, "SELECT id FROM currency_transactions WHERE reverts = ANY($1)", &[&ids]).await?.is_empty() { bail!("this money change was already reverted"); }

    let mut changes = Vec::new();
    for row in &rows {
        let (user, currency) = (js::to_string(&row["user_id"]), row["currency_id"].as_i64().unwrap_or(0) as i32);
        let balance = rows_json(&transaction, "SELECT balance FROM balances WHERE user_id = $1 AND currency_id = $2 FOR UPDATE", &[&user, &currency]).await?.first().and_then(|row| row["balance"].as_i64());
        let Some(balance) = balance else { bail!("the user has no balance in this money system") };
        changes.push((row["delta"].as_i64().unwrap_or(0), balance));
    }
    let amounts = match plan(&changes, partial) {
        Ok(amounts) => amounts,
        Err(shortage) => {
            let row = &rows[shortage.index];
            let user = UserIdentity { id: js::to_string(&row["user_id"]), login: js::to_string(&row["login"]), display_name: js::to_string(&row["display_name"]) };
            return Ok(json!({"status": "insufficient_funds", "user_name": name_of(&user), "currency_name": row["name"], "available": shortage.available, "needed": shortage.needed}));
        }
    };

    let mut done = Vec::new();
    for ((row, (_, previous)), amount) in rows.iter().zip(&changes).zip(&amounts) {
        let user = UserIdentity { id: js::to_string(&row["user_id"]), login: js::to_string(&row["login"]), display_name: js::to_string(&row["display_name"]) };
        let (currency, original, balance) = (row["currency_id"].as_i64().unwrap_or(0) as i32, row["id"].as_i64().unwrap_or(0), previous + amount);
        let reason: String = format!("revert: {}", js::to_string(&row["reason"])).chars().take(200).collect();
        transaction.execute("UPDATE balances SET balance = $3 WHERE user_id = $1 AND currency_id = $2", &[&user.id, &currency, &balance]).await?;
        transaction.execute("
            INSERT INTO currency_transactions (user_id, currency_id, delta, balance_after, reason, interaction_uuid, transfer_id, reverts)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
            &[&user.id, &currency, amount, &balance, &reason, &row["interaction_uuid"].as_str(), &row["transfer_id"].as_str(), &original]).await?;
        done.push((user, js::to_string(&row["key"]), *previous, balance, reason));
    }
    transaction.commit().await?;

    let mut answer = Vec::new();
    for (user, key, previous, balance, reason) in done {
        log::notice(&format!("{key} of {}: {previous} -> {balance} ({reason})", name_of(&user)));
        notify::users_changed([user.id.as_str()]);
        answer.push(json!({"user_id": user.id, "user_name": name_of(&user), "currency": key, "previous_balance": previous, "balance": balance}));
        if let Some(currency) = currencies::find(&key) { events::currency_changed(user, currency.for_events(), previous, balance, &reason); }
    }
    Ok(json!({"status": "okay", "changes": answer}))
}

fn name_of(user: &UserIdentity) -> &str { [&user.display_name, &user.login, &user.id].into_iter().find(|name| !name.is_empty()).map_or("", String::as_str) }

/// The interaction (or other cause) a macro runs for; auto macros have none.
pub fn interaction_of(variables: &Variables) -> Option<String> {
    ["interactionUuid", "eventUuid"].iter().find_map(|key| variables.get(key).filter(|uuid| !uuid.is_null())).map(|uuid| js::to_string(&uuid)).filter(|uuid| !uuid.is_empty())
}

/// Who started an event, from its macro variables: `user...`, of the event or of the channel point.
pub fn user_of(variables: &Map<String, Value>) -> Option<UserIdentity> {
    let read = |object: &Map<String, Value>| {
        let text = |key: &str| object.get(key).filter(|value| value.is_string() || value.is_number()).map(js::to_string).unwrap_or_default();
        let user = UserIdentity { id: text("userId"), login: text("userName"), display_name: text("userDisplayName") };
        (user != UserIdentity::default()).then_some(user)
    };
    read(variables).or_else(|| ["event", "channelPoint"].iter().find_map(|key| variables.get(*key).and_then(Value::as_object).and_then(read)))
}

pub fn register_apis() -> Result<(), String> {
    register(FnApi::post("interaction/log", "interaction_log", |data| async move {
        list(&data).await.unwrap_or_else(|error| super::api_error(&error, "failed to load the interaction log"))
    }))?;
    register(FnApi::post("interaction/log/revert", "interaction_log_revert", |data| async move {
        let Some(id) = data["id"].as_i64() else { return json!({"error": "the id of a money change is required"}) };
        revert(id, data.get("partial").is_some_and(js::truthy)).await.unwrap_or_else(|error| super::api_error(&error, "failed to revert the money change"))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reverting_books_the_opposite() {
        assert_eq!(plan(&[(50, 80)], false), Ok(vec![-50]));
        assert_eq!(plan(&[(-50, 0)], false), Ok(vec![50]), "a price is paid back");
        assert_eq!(plan(&[(-30, 5), (30, 100)], false), Ok(vec![30, -30]), "both sides of a transfer");
    }

    #[test]
    fn spent_money_is_only_taken_back_partly_on_request() {
        assert_eq!(plan(&[(50, 20)], false), Err(Shortage { index: 0, available: 20, needed: 50 }));
        assert_eq!(plan(&[(50, 20)], true), Ok(vec![-20]));
        assert_eq!(plan(&[(30, 10), (-30, 5)], true), Ok(vec![-10, 10]), "the sender gets no more than was taken");
        assert_eq!(plan(&[(-30, 5), (30, 0)], true), Err(Shortage { index: 1, available: 0, needed: 30 }), "nothing is left");
    }

    #[tokio::test]
    async fn money_changes_know_their_cause() {
        assert!(cause().interaction.is_none() && cause().transfer.is_none());
        caused_by(Some("command_1".into()), async {
            assert_eq!(cause().interaction.as_deref(), Some("command_1"));
            as_transfer(async { assert!(cause().interaction.is_some() && cause().transfer.is_some()); }).await;
            assert!(cause().transfer.is_none());
        }).await;
    }

    #[test]
    fn long_values_are_cut() {
        assert_eq!(shortened(json!({"a": 1})), json!({"a": 1}));
        let text = shortened(json!(["x".repeat(MAX_VALUE)]));
        assert!(text.as_str().is_some_and(|text| text.chars().count() == MAX_VALUE + 1 && text.starts_with("[\"x")));
    }

    #[tokio::test]
    async fn without_a_database_the_variable_still_changes() {
        let mut ran = false;
        track_variable("log_test", "", None, async { ran = true; Ok(()) }).await.unwrap();
        assert!(ran);
        assert!(track_variable("log_test", "", None, async { bail!("no") }).await.is_err());
    }

    #[test]
    fn the_user_comes_from_the_event() {
        let user = |value: Value| user_of(value.as_object().unwrap()).map(|user| user.login);
        assert_eq!(user(json!({"userName": "bob", "event": {"userName": "x"}})), Some("bob".into()));
        assert_eq!(user(json!({"channelPoint": {"userId": "1", "userName": "eve"}})), Some("eve".into()));
        assert_eq!(user(json!({"event": {"title": "x"}, "userName": null})), None);
    }
}
