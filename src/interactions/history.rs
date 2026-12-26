//! What ran and which variables it changed, for the interaction log (table `interaction_log`).
use super::queue::Interaction;
use crate::{database::{self, connection, is_ready}, internal::{log, runtime}, macros::js, server::registry, variables};
use anyhow::{bail, Result};
use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::future::Future;
use tokio::sync::Mutex;

/// Older entries are forgotten.
const KEEP_DAYS: i32 = 90;
/// Longer values and errors are cut.
const MAX_TEXT: usize = 500;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VariableChange {
    pub key: String,
    /// `None`: did not exist.
    pub old_value: Option<Value>,
    /// `None`: deleted.
    pub new_value: Option<Value>,
    pub created_at: String,
    /// Whether the old value was persistent.
    pub was_persistent: bool,
    /// This change takes an earlier one back.
    pub is_revert: bool,
    pub reverted: bool,
}

impl VariableChange {
    /// A cut value is lost, so it cannot be put back.
    pub fn can_revert(&self) -> bool { !self.is_revert && !self.reverted && !self.old_value.as_ref().is_some_and(is_cut) }
}

/// Changes the log in the background, in order; nothing waits for it. Skipped without a database.
fn write(uuid: String, work: impl Future<Output = Result<()>> + Send + 'static) {
    static WRITING: Mutex<()> = Mutex::const_new(());
    if !is_ready() { return; }
    runtime::spawn(async move {
        let written = { let _guard = WRITING.lock().await; work.await };
        match written {
            Ok(()) => registry::notify("notify_interaction_log_update", json!({"uuid": uuid})),
            Err(error) => log::warn(&format!("storing the interaction log failed: {}", database::error_message(&error))),
        }
    });
}

/// Logs an interaction that is over.
pub fn record(interaction: Interaction) { write(interaction.uuid.clone(), finish(interaction)); }

async fn finish(interaction: Interaction) -> Result<()> {
    let (source, state) = (js::to_string(&json!(interaction.source)), js::to_string(&json!(interaction.state)));
    let user = interaction.user.map(|user| *user).unwrap_or_default();
    let user_id = Some(&user.id).filter(|id| !id.is_empty());
    let user_name = if user.display_name.is_empty() { &user.login } else { &user.display_name };
    let client = connection().await?;
    // Its macro may have logged variables before it was over: they stay.
    client.execute("
        INSERT INTO interaction_log (uuid, name, source, state, user_id, user_name, error, created_at, finished_at)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8::text::timestamptz, $9::text::timestamptz)
        ON CONFLICT (uuid) DO UPDATE SET name = EXCLUDED.name, source = EXCLUDED.source, state = EXCLUDED.state, user_id = EXCLUDED.user_id,
            user_name = EXCLUDED.user_name, error = EXCLUDED.error, created_at = EXCLUDED.created_at, finished_at = EXCLUDED.finished_at",
        &[&interaction.uuid, &interaction.name, &source, &state, &user_id, user_name, &interaction.error.map(|error| cut(&error)), &interaction.created_at, &interaction.finished_at]).await?;
    client.execute("DELETE FROM interaction_log WHERE created_at < now() - make_interval(days => $1)", &[&KEEP_DAYS]).await?;
    Ok(())
}

async fn add_change(uuid: String, name: String, change: VariableChange) -> Result<()> {
    connection().await?.execute("
        INSERT INTO interaction_log (uuid, name, state, created_at, variables) VALUES ($1, $2, 'finished', $3::text::timestamptz, $4)
        ON CONFLICT (uuid) DO UPDATE SET variables = interaction_log.variables || EXCLUDED.variables",
        &[&uuid, &name, &change.created_at, &json!([change])]).await?;
    Ok(())
}

/// Runs `change`, which sets or deletes the variable `key`, and logs what became of it. `name` is for a
/// change without an interaction. Automatic writes (auto macros, poll results) do not come through here:
/// they would bury everything else.
pub async fn track_variable(key: &str, name: &str, interaction: Option<String>, change: impl Future<Output = Result<()>>) -> Result<()> {
    if !is_ready() { return change.await; }
    let (old, was_persistent) = (variables::get(key).await, variables::is_persistent(key).await);
    change.await?;
    let new = variables::get(key).await;
    if old == new { return Ok(()); }
    let cause = interaction.unwrap_or_else(|| format!("variable_{}", uuid::Uuid::new_v4()));
    let (name, change) = (name.to_owned(), VariableChange { key: key.to_owned(), old_value: old.map(shortened), new_value: new.map(shortened), created_at: now(), was_persistent, is_revert: false, reverted: false });
    write(cause.clone(), add_change(cause, name, change));
    Ok(())
}

#[derive(Debug, PartialEq)]
pub enum Reverted {
    Done,
    /// Something else changed the variable since; nothing was done.
    Changed { current: Option<Value> },
}

/// Puts the old value of the variable change number `index` of an entry back. `overwrite` also does that when
/// the variable has changed since.
pub async fn revert_variable(entry: &str, index: i32, overwrite: bool) -> Result<Reverted> {
    // One at a time, so that a change is not taken back twice.
    static REVERTING: Mutex<()> = Mutex::const_new(());
    let _guard = REVERTING.lock().await;
    let client = connection().await?;
    let row = client.query_opt("SELECT variables -> $2::int FROM interaction_log WHERE uuid = $1", &[&entry, &index]).await?;
    let Some(change) = row.and_then(|row| row.get::<_, Option<Value>>(0)) else { bail!("this variable change does not exist") };
    let change: VariableChange = serde_json::from_value(change)?;
    if change.is_revert { bail!("a revert cannot be reverted"); }
    if change.reverted { bail!("this variable change was already reverted"); }
    if !change.can_revert() { bail!("the old value was too long for the log"); }
    let current = variables::get(&change.key).await;
    if !overwrite && current.clone().map(shortened) != change.new_value { return Ok(Reverted::Changed { current }); }

    let is_persistent = variables::is_persistent(&change.key).await;
    variables::restore(&change.key, change.old_value.clone(), change.was_persistent).await?;
    log::notice(&format!("variable {} was put back to an earlier value", change.key));
    let revert = VariableChange {
        key: change.key, old_value: current.map(shortened), new_value: change.old_value, created_at: now(),
        was_persistent: is_persistent, is_revert: true, reverted: false,
    };
    client.execute("UPDATE interaction_log SET variables = jsonb_set(variables, ARRAY[$2::int::text, 'reverted'], 'true') || $3 WHERE uuid = $1", &[&entry, &index, &json!([revert])]).await?;
    registry::notify("notify_interaction_log_update", json!({"uuid": entry}));
    Ok(Reverted::Done)
}

/// UTC with milliseconds, like the timestamps of the database.
fn now() -> String { Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true) }

fn cut(text: &str) -> String {
    if text.chars().count() <= MAX_TEXT { return text.to_owned(); }
    format!("{}…", text.chars().take(MAX_TEXT).collect::<String>())
}

fn is_cut(value: &Value) -> bool { value.as_str().is_some_and(|text| text.ends_with('…') && text.chars().count() == MAX_TEXT + 1) }

fn shortened(value: Value) -> Value {
    let text = value.as_str().map_or_else(|| value.to_string(), str::to_owned);
    let short = cut(&text);
    if short == text { value } else { json!(short) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change() -> VariableChange {
        VariableChange { key: "mood".into(), old_value: Some(json!("calm")), new_value: Some(json!(1)), created_at: now(), was_persistent: false, is_revert: false, reverted: false }
    }

    #[test]
    fn a_change_is_reverted_once_and_only_with_its_whole_value() {
        assert!(change().can_revert());
        assert!(VariableChange { old_value: None, ..change() }.can_revert(), "the variable is deleted again");
        assert!(!VariableChange { reverted: true, ..change() }.can_revert());
        assert!(!VariableChange { is_revert: true, ..change() }.can_revert());
        assert!(!VariableChange { old_value: Some(shortened(json!("x".repeat(MAX_TEXT + 1)))), ..change() }.can_revert());
    }

    #[test]
    fn long_values_are_cut() {
        assert_eq!(shortened(json!({"a": 1})), json!({"a": 1}));
        let text = shortened(json!(["x".repeat(MAX_TEXT)]));
        assert!(text.as_str().is_some_and(|text| text.chars().count() == MAX_TEXT + 1 && text.starts_with("[\"x")));
    }

    #[tokio::test]
    async fn without_a_database_the_variable_still_changes() {
        let mut ran = false;
        track_variable("log_test", "", None, async { ran = true; Ok(()) }).await.unwrap();
        assert!(ran);
        assert!(track_variable("log_test", "", None, async { bail!("no") }).await.is_err());
    }
}
