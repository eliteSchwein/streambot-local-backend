//! What ran and which variables it changed, for the interaction log. Kept in memory and in the cache
//! backend (Redis or file), in chunks, so that a new entry does not rewrite the whole log.
use super::queue::{Interaction, Source, State};
use crate::{abstracts::cache::SharedCache, cache::try_get_cache, internal::{log, runtime}, server::registry, variables};
use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeSet, future::Future};
use tokio::sync::Mutex;

const CACHE_PREFIX: &str = "interaction_log:";
/// Entries per cache key.
const CHUNK: u64 = 50;
/// Older entries are forgotten, and the oldest ones when there are too many.
const KEEP_DAYS: i64 = 90;
const MAX_ENTRIES: usize = 5_000;
/// Longer values and errors are cut.
const MAX_TEXT: usize = 500;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// The uuid of the interaction, or of what else caused the changes.
    pub key: String,
    pub name: String,
    /// `None`: only variable changes, no interaction.
    pub source: Option<Source>,
    pub state: State,
    pub user_id: Option<String>,
    pub user_name: String,
    pub error: Option<String>,
    /// UTC with milliseconds, so the texts sort by time.
    pub created_at: String,
    pub finished_at: Option<String>,
    pub variables: Vec<VariableChange>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VariableChange {
    pub key: String,
    /// `None`: did not exist.
    pub old_value: Option<Value>,
    /// `None`: deleted.
    pub new_value: Option<Value>,
    pub created_at: String,
    /// Whether the old value was persistent; unknown in entries of older versions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub was_persistent: Option<bool>,
    /// This change takes an earlier one back.
    #[serde(default)]
    pub is_revert: bool,
    #[serde(default)]
    pub reverted: bool,
}

impl VariableChange {
    /// A cut value is lost, so it cannot be put back.
    pub fn can_revert(&self) -> bool { !self.is_revert && !self.reverted && !self.old_value.as_ref().is_some_and(is_cut) }
}

struct Log {
    cache: SharedCache,
    /// Oldest first, with a number that never changes: it decides the chunk.
    entries: Vec<(u64, Entry)>,
    next: u64,
    dirty: BTreeSet<u64>,
}

static LOG: Mutex<Option<Log>> = Mutex::const_new(None);

impl Log {
    async fn open(cache: SharedCache) -> Result<Self> {
        let (mut entries, mut next) = (Vec::new(), 0);
        for key in cache.keys(CACHE_PREFIX).await.map_err(|error| anyhow!(error))? {
            let Some(chunk) = key.strip_prefix(CACHE_PREFIX).and_then(|chunk| chunk.parse::<u64>().ok()) else { continue };
            // A new chunk, so that an unreadable one is never overwritten.
            next = next.max((chunk + 1) * CHUNK);
            let Some(value) = cache.get(&key).await.map_err(|error| anyhow!(error))? else { continue };
            match serde_json::from_value::<Vec<(u64, Entry)>>(value) {
                Ok(stored) => entries.extend(stored),
                Err(error) => log::warn(&format!("part {chunk} of the interaction log is unreadable: {error}")),
            }
        }
        entries.sort_by_key(|(number, _)| *number);
        Ok(Self { cache, entries, next, dirty: BTreeSet::new() })
    }

    /// The entry with this key; `create` makes it when there is none.
    fn entry(&mut self, key: &str, create: impl FnOnce() -> Entry) -> &mut Entry {
        let index = self.entries.iter().rposition(|(_, entry)| entry.key == key).unwrap_or_else(|| {
            self.entries.push((self.next, create()));
            self.next += 1;
            self.entries.len() - 1
        });
        let (number, entry) = &mut self.entries[index];
        self.dirty.insert(*number / CHUNK);
        entry
    }

    fn finish(&mut self, interaction: Interaction) {
        let user = interaction.user.map(|user| *user).unwrap_or_default();
        let finished = Entry {
            key: interaction.uuid,
            name: interaction.name,
            source: Some(interaction.source),
            state: interaction.state,
            user_name: if user.display_name.is_empty() { user.login } else { user.display_name },
            user_id: Some(user.id).filter(|id| !id.is_empty()),
            error: interaction.error.map(|error| cut(&error)),
            created_at: interaction.created_at,
            finished_at: interaction.finished_at,
            variables: Vec::new(),
        };
        let entry = self.entry(&finished.key, || finished.clone());
        // Its macro may have changed variables before it was over.
        let variables = std::mem::take(&mut entry.variables);
        *entry = Entry { variables, ..finished };
    }

    fn change(&mut self, cause: String, name: String, change: VariableChange) {
        let created_at = change.created_at.clone();
        self.entry(&cause.clone(), || Entry {
            key: cause, name, source: None, state: State::Finished, user_id: None, user_name: String::new(),
            error: None, created_at, finished_at: None, variables: Vec::new(),
        }).variables.push(change);
    }

    fn variable(&self, entry: &str, index: usize) -> Option<&VariableChange> {
        self.entries.iter().rev().find(|(_, logged)| logged.key == entry)?.1.variables.get(index)
    }

    fn reverted(&mut self, entry: &str, index: usize, revert: VariableChange) {
        let Some((number, entry)) = self.entries.iter_mut().rev().find(|(_, logged)| logged.key == entry) else { return };
        if let Some(change) = entry.variables.get_mut(index) { change.reverted = true; }
        entry.variables.push(revert);
        self.dirty.insert(*number / CHUNK);
    }

    fn forget_user(&mut self, id: &str) {
        for (number, entry) in self.entries.iter_mut().filter(|(_, entry)| entry.user_id.as_deref() == Some(id)) {
            entry.user_id = None;
            entry.user_name.clear();
            self.dirty.insert(*number / CHUNK);
        }
    }

    fn prune(&mut self, now: DateTime<Utc>) {
        let oldest = timestamp(now - Duration::days(KEEP_DAYS));
        let surplus = self.entries.len().saturating_sub(MAX_ENTRIES);
        let old = self.entries.iter().take_while(|(_, entry)| entry.created_at < oldest).count();
        for (number, _) in self.entries.drain(..surplus.max(old)) { self.dirty.insert(number / CHUNK); }
    }

    /// Writes the chunks that changed. What fails stays dirty for the next time.
    async fn save(&mut self) -> Result<()> {
        while let Some(chunk) = self.dirty.first().copied() {
            let stored: Vec<_> = self.entries.iter().filter(|(number, _)| number / CHUNK == chunk).collect();
            let key = format!("{CACHE_PREFIX}{chunk}");
            if stored.is_empty() { self.cache.delete(&key).await.map(|_| ()) } else { self.cache.set(&key, json!(stored)).await }.map_err(|error| anyhow!(error))?;
            self.dirty.remove(&chunk);
        }
        Ok(())
    }
}

async fn with_log<T>(work: impl FnOnce(&mut Log) -> T) -> Result<T> {
    let mut log = LOG.lock().await;
    if log.is_none() { *log = Some(Log::open(try_get_cache().ok_or_else(|| anyhow!("the cache is not ready"))?).await?); }
    let log = log.as_mut().ok_or_else(|| anyhow!("the interaction log is not loaded"))?;
    let result = work(log);
    if !log.dirty.is_empty() {
        log.prune(Utc::now());
        log.save().await?;
    }
    Ok(result)
}

/// Changes the log in the background; nothing waits for it.
fn write(key: String, work: impl FnOnce(&mut Log) + Send + 'static) {
    if try_get_cache().is_none() { return; }
    runtime::spawn(async move {
        match with_log(work).await {
            Ok(()) => registry::notify("notify_interaction_log_update", json!({"uuid": key})),
            Err(error) => log::warn(&format!("storing the interaction log failed: {error:#}")),
        }
    });
}

/// Logs an interaction that is over.
pub fn record(interaction: Interaction) { write(interaction.uuid.clone(), move |log| log.finish(interaction)); }

/// Runs `change`, which sets or deletes the variable `key`, and logs what became of it. `name` is for a
/// change without an interaction. Automatic writes (auto macros, poll results) do not come through here:
/// they would bury everything else.
pub async fn track_variable(key: &str, name: &str, interaction: Option<String>, change: impl Future<Output = Result<()>>) -> Result<()> {
    let (old, was_persistent) = (variables::get(key).await, variables::is_persistent(key).await);
    change.await?;
    let new = variables::get(key).await;
    if old == new { return Ok(()); }
    let cause = interaction.unwrap_or_else(|| format!("variable_{}", uuid::Uuid::new_v4()));
    let (name, change) = (name.to_owned(), VariableChange { key: key.to_owned(), old_value: old.map(shortened), new_value: new.map(shortened), created_at: timestamp(Utc::now()), was_persistent: Some(was_persistent), is_revert: false, reverted: false });
    write(cause.clone(), move |log| log.change(cause, name, change));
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
pub async fn revert_variable(entry: &str, index: usize, overwrite: bool) -> Result<Reverted> {
    // One at a time, so that a change is not taken back twice.
    static REVERTING: Mutex<()> = Mutex::const_new(());
    let _guard = REVERTING.lock().await;
    let change = with_log(|log| log.variable(entry, index).cloned()).await?.ok_or_else(|| anyhow!("this variable change does not exist"))?;
    if change.is_revert { bail!("a revert cannot be reverted"); }
    if change.reverted { bail!("this variable change was already reverted"); }
    if !change.can_revert() { bail!("the old value was too long for the log"); }
    let current = variables::get(&change.key).await;
    if !overwrite && current.clone().map(shortened) != change.new_value { return Ok(Reverted::Changed { current }); }

    let is_persistent = variables::is_persistent(&change.key).await;
    variables::restore(&change.key, change.old_value.clone(), change.was_persistent.unwrap_or(is_persistent)).await?;
    log::notice(&format!("variable {} was put back to an earlier value", change.key));
    let revert = VariableChange {
        key: change.key, old_value: current.map(shortened), new_value: change.old_value, created_at: timestamp(Utc::now()),
        was_persistent: Some(is_persistent), is_revert: true, reverted: false,
    };
    with_log(|log| log.reverted(entry, index, revert)).await?;
    registry::notify("notify_interaction_log_update", json!({"uuid": entry}));
    Ok(Reverted::Done)
}

/// Everything in the log, oldest first.
pub async fn entries() -> Result<Vec<Entry>> { with_log(|log| log.entries.iter().map(|(_, entry)| entry.clone()).collect()).await }

/// The user was deleted: what ran stays, without them.
pub async fn forget_user(id: &str) -> Result<()> { with_log(|log| log.forget_user(id)).await }

fn timestamp(time: DateTime<Utc>) -> String { time.to_rfc3339_opts(SecondsFormat::Millis, true) }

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
    use crate::{cache::FileCache, database::users::UserIdentity};
    use std::sync::Arc;

    fn interaction(uuid: &str, created_at: DateTime<Utc>) -> Interaction {
        Interaction {
            uuid: uuid.into(), name: "Command: !x".into(), source: Source::Command, state: State::Finished, created_at: timestamp(created_at),
            started_at: None, finished_at: None, duration: 0.0, eta: None, eta_seconds: 0, alert_count: 0, error: None,
            user: Some(Box::new(UserIdentity { id: "1".into(), login: "bob".into(), display_name: String::new() })),
        }
    }

    fn change(key: &str) -> VariableChange { VariableChange { key: key.into(), old_value: None, new_value: Some(json!(1)), created_at: timestamp(Utc::now()), was_persistent: Some(false), is_revert: false, reverted: false } }

    async fn open(folder: &std::path::Path) -> Log { Log::open(Arc::new(FileCache::open(folder.join("cache.json")).await.unwrap())).await.unwrap() }

    fn folder() -> std::path::PathBuf { std::env::temp_dir().join(format!("streambot-history-{}", uuid::Uuid::new_v4())) }

    #[tokio::test]
    async fn an_interaction_keeps_its_variables_and_survives_a_restart() {
        let folder = folder();
        let mut log = open(&folder).await;
        log.change("a".into(), String::new(), change("mood"));
        log.finish(interaction("a", Utc::now()));
        log.change("a".into(), String::new(), change("scene"));
        log.save().await.unwrap();

        let mut log = open(&folder).await;
        assert_eq!(log.entries.len(), 1);
        let entry = &log.entries[0].1;
        assert_eq!((entry.name.as_str(), entry.source, entry.user_name.as_str()), ("Command: !x", Some(Source::Command), "bob"));
        assert_eq!(entry.variables.iter().map(|change| change.key.as_str()).collect::<Vec<_>>(), ["mood", "scene"]);

        log.forget_user("1");
        log.finish(interaction("b", Utc::now()));
        log.save().await.unwrap();
        let log = open(&folder).await;
        assert_eq!(log.entries.iter().map(|(_, entry)| (entry.key.as_str(), entry.user_name.as_str())).collect::<Vec<_>>(), [("a", ""), ("b", "bob")]);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[tokio::test]
    async fn a_reverted_change_stays_in_its_entry() {
        let folder = folder();
        let mut log = open(&folder).await;
        log.change("a".into(), String::new(), change("mood"));
        assert!(log.variable("a", 0).unwrap().can_revert());
        log.reverted("a", 0, VariableChange { is_revert: true, ..change("mood") });
        log.save().await.unwrap();
        let log = open(&folder).await;
        assert!(log.variable("a", 0).unwrap().reverted && log.variable("a", 1).unwrap().is_revert);
        assert!(!log.variable("a", 0).unwrap().can_revert() && !log.variable("a", 1).unwrap().can_revert());
        assert!(log.variable("a", 2).is_none() && log.variable("b", 0).is_none());
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn changes_of_older_versions_can_be_reverted() {
        let change: VariableChange = serde_json::from_value(json!({"key": "a", "old_value": null, "new_value": 1, "created_at": ""})).unwrap();
        assert!(change.can_revert() && change.was_persistent.is_none());
    }

    #[tokio::test]
    async fn old_and_surplus_entries_leave_the_cache() {
        let folder = folder();
        let mut log = open(&folder).await;
        for number in 0..CHUNK { log.finish(interaction(&format!("old{number}"), Utc::now() - Duration::days(KEEP_DAYS + 1))); }
        for number in 0..MAX_ENTRIES + 1 { log.finish(interaction(&number.to_string(), Utc::now())); }
        log.save().await.unwrap();
        log.prune(Utc::now());
        assert_eq!(log.dirty.iter().copied().collect::<Vec<_>>(), [0, 1], "only the chunks that lost something");
        log.save().await.unwrap();
        let log = open(&folder).await;
        assert_eq!((log.entries.len(), log.entries[0].1.key.as_str()), (MAX_ENTRIES, "1"));
        assert!(log.cache.get("interaction_log:0").await.unwrap().is_none());
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[tokio::test]
    async fn an_unreadable_chunk_is_kept() {
        let folder = folder();
        let mut log = open(&folder).await;
        log.cache.set("interaction_log:3", json!("broken")).await.unwrap();
        log = Log::open(log.cache).await.unwrap();
        log.finish(interaction("a", Utc::now()));
        log.save().await.unwrap();
        assert_eq!(log.cache.get("interaction_log:3").await.unwrap(), Some(json!("broken")));
        assert_eq!(log.entries[0].0, 4 * CHUNK);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn long_values_are_cut() {
        assert_eq!(shortened(json!({"a": 1})), json!({"a": 1}));
        let text = shortened(json!(["x".repeat(MAX_TEXT)]));
        assert!(!VariableChange { old_value: Some(text.clone()), ..change("a") }.can_revert(), "the rest of the value is gone");
        assert!(text.as_str().is_some_and(|text| text.chars().count() == MAX_TEXT + 1 && text.starts_with("[\"x")));
    }

    #[tokio::test]
    async fn a_failed_change_stays_an_error() {
        assert!(track_variable("log_test", "", None, async { Ok(()) }).await.is_ok());
        assert!(track_variable("log_test", "", None, async { Err(anyhow!("no")) }).await.is_err());
    }
}
