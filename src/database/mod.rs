//! The optional Postgres database for users and money systems (TS DatabaseHelper). Connecting
//! never fails the startup: it is retried in the background (Postgres often starts after the
//! backend) and the state is shown in the integrations view.
//! Rows are turned into JSON by column type, with the same shapes `pg` gave the TS backend
//! (BIGINT as number, timestamps as `toISOString()` strings).
pub mod backup;
pub mod commands;
pub mod currencies;
pub mod events;
pub mod interaction_log;
pub mod macro_task;
pub mod migrations;
pub mod notify;
pub mod users;

use crate::{integrations, internal::{log, runtime}};
use anyhow::Result;
use chrono::{DateTime, SecondsFormat, Utc};
use deadpool_postgres::{Config, Pool, Runtime};
use futures_util::future::BoxFuture;
use serde_json::{json, Map, Value};
use std::{sync::{LazyLock, Mutex, MutexGuard}, time::Duration};
use tokio::task::AbortHandle;
use tokio_postgres::{types::{ToSql, Type}, NoTls, Row};

pub use deadpool_postgres::{Client, GenericClient};

/// Same lock id as TS, so two backends on one database do not migrate at once.
const MIGRATION_LOCK: i64 = 727274;
const RETRY_DELAYS_SECONDS: [u64; 5] = [2, 5, 10, 30, 60];

pub type Params<'a> = &'a [&'a (dyn ToSql + Sync)];
type ReadyListener = fn() -> BoxFuture<'static, ()>;

/// TS `DatabaseUnavailableError`.
#[derive(Debug)]
pub struct Unavailable;
impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("postgres database is not connected") }
}
impl std::error::Error for Unavailable {}

#[derive(Default)]
struct State {
    pool: Option<Pool>,
    /// Bumped by every (dis)connect; attempts of an older one give up.
    generation: u64,
    retry: Option<AbortHandle>,
    retry_attempt: usize,
    listeners: Vec<ReadyListener>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Default::default);

fn state() -> MutexGuard<'static, State> { STATE.lock().unwrap_or_else(|e| e.into_inner()) }

/// TS `isDatabaseReady`.
pub fn is_ready() -> bool { state().pool.is_some() }

/// TS `onDatabaseReady`: runs every time the database (re)connected and migrated.
pub fn on_ready(listener: ReadyListener) { state().listeners.push(listener); }

/// A pooled connection; `Unavailable` while there is no database.
pub async fn connection() -> Result<Client> {
    let pool = state().pool.clone().ok_or(Unavailable)?;
    Ok(pool.get().await?)
}

/// TS `query`: every row as a JSON object.
pub async fn query(text: &str, params: Params<'_>) -> Result<Vec<Value>> { rows_json(&connection().await?, text, params).await }

/// TS `queryOne`.
pub async fn query_one(text: &str, params: Params<'_>) -> Result<Option<Value>> { Ok(query(text, params).await?.into_iter().next()) }

pub async fn rows_json(client: &impl GenericClient, text: &str, params: Params<'_>) -> Result<Vec<Value>> {
    Ok(client.query(text, params).await?.iter().map(row_to_json).collect())
}

pub async fn row_json(client: &impl GenericClient, text: &str, params: Params<'_>) -> Result<Option<Value>> {
    Ok(rows_json(client, text, params).await?.into_iter().next())
}

/// JS `Date.toJSON()`: UTC, milliseconds.
fn timestamp(value: DateTime<Utc>) -> Value { json!(value.to_rfc3339_opts(SecondsFormat::Millis, true)) }

/// One row by the types of its columns; types without a mapping become `null`.
pub fn row_to_json(row: &Row) -> Value {
    let mut object = Map::new();
    for (index, column) in row.columns().iter().enumerate() {
        let ty = column.type_();
        let value = if *ty == Type::INT2 { row.get::<_, Option<i16>>(index).map(|v| json!(v)) }
            else if *ty == Type::INT4 { row.get::<_, Option<i32>>(index).map(|v| json!(v)) }
            else if *ty == Type::INT8 { row.get::<_, Option<i64>>(index).map(|v| json!(v)) }
            else if *ty == Type::BOOL { row.get::<_, Option<bool>>(index).map(|v| json!(v)) }
            else if *ty == Type::TEXT || *ty == Type::VARCHAR || *ty == Type::NAME || *ty == Type::BPCHAR { row.get::<_, Option<String>>(index).map(|v| json!(v)) }
            else if *ty == Type::JSON || *ty == Type::JSONB { row.get::<_, Option<Value>>(index) }
            else if *ty == Type::TIMESTAMPTZ { row.get::<_, Option<DateTime<Utc>>>(index).map(timestamp) }
            else { None };
        object.insert(column.name().to_owned(), value.unwrap_or(Value::Null));
    }
    Value::Object(object)
}

/// The message `pg` would give: the server's own for database errors.
pub fn error_message(error: &anyhow::Error) -> String {
    if let Some(error) = error.downcast_ref::<tokio_postgres::Error>() {
        return error.as_db_error().map_or_else(|| error.to_string(), |db| db.message().to_owned());
    }
    // The whole chain, e.g. `... error connecting to server: Connection refused (os error 111)`.
    format!("{error:#}")
}

/// A unique constraint was violated (`23505`).
pub fn is_unique_violation(error: &anyhow::Error) -> bool {
    error.downcast_ref::<tokio_postgres::Error>().and_then(|error| error.code()).is_some_and(|code| *code == tokio_postgres::error::SqlState::UNIQUE_VIOLATION)
}

/// TS `databaseApiError`: the uniform API error.
pub fn api_error(error: &anyhow::Error, fallback: &str) -> Value {
    if error.downcast_ref::<Unavailable>().is_some() { return json!({"error": "the database is not reachable - retrying automatically"}); }
    log::warn(fallback);
    log::warn(&format!("{error:#}"));
    let message = error_message(error);
    json!({"error": if message.is_empty() { fallback.to_owned() } else { message }})
}

// ---- connecting -----------------------------------------------------------------------------

/// Integration settings override the optional `[database]` values from `.env`.
async fn pool_config() -> (Config, String) {
    let stored = integrations::postgres().await;
    let file_settings = crate::config::try_get().and_then(|config| config.section("database"));
    pool_config_from(&stored, file_settings)
}

fn pool_config_from(stored: &Value, file_settings: Option<&std::collections::BTreeMap<String, String>>) -> (Config, String) {
    let file_value = |key: &str| file_settings.and_then(|settings| settings.get(key)).filter(|value| !value.is_empty()).cloned();
    let text = |key: &str, fallback: &str| stored.get(key).filter(|v| !v.is_null()).map_or_else(|| file_value(key).unwrap_or_else(|| fallback.to_owned()), crate::macros::js::to_string);
    let user = stored.get("user").filter(|value| !value.is_null()).map(crate::macros::js::to_string).filter(|user| !user.is_empty())
        .or_else(|| file_value("user")).or_else(|| std::env::var("USER").ok().or_else(|| std::env::var("LOGNAME").ok())).unwrap_or_else(|| "postgres".to_owned());
    let mut config = Config::new();
    config.host = Some(text("host", "/var/run/postgresql"));
    let port = stored.get("port").map(crate::macros::js::to_number).filter(|port| port.is_finite() && *port > 0.0).map(|port| port as u16)
        .or_else(|| file_value("port").and_then(|port| port.parse::<u16>().ok()).filter(|port| *port > 0)).unwrap_or(5432);
    config.port = Some(port);
    config.dbname = Some(text("database", "streambot"));
    config.user = Some(user.clone());
    config.password = Some(text("password", "")).filter(|password| !password.is_empty());
    config.application_name = Some("streambot".to_owned());
    config.connect_timeout = Some(Duration::from_secs(10));
    config.pool = Some(deadpool_postgres::PoolConfig::new(5));
    (config, user)
}

async fn run_migrations(client: &mut Client) -> Result<i32> {
    client.batch_execute("CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at TIMESTAMPTZ NOT NULL DEFAULT now())").await?;
    // Serialise migrations if two backends ever point at the same database.
    client.execute("SELECT pg_advisory_lock($1)", &[&MIGRATION_LOCK]).await?;
    let result = apply_migrations(client).await;
    let _ = client.execute("SELECT pg_advisory_unlock($1)", &[&MIGRATION_LOCK]).await;
    result?;
    Ok(migrations::latest_version())
}

async fn apply_migrations(client: &mut Client) -> Result<()> {
    let applied: Vec<i32> = client.query("SELECT version FROM schema_migrations", &[]).await?.iter().map(|row| row.get(0)).collect();
    for migration in migrations::MIGRATIONS.iter().filter(|migration| !applied.contains(&migration.version)) {
        log::regular(&format!("postgres migration {}: {}", migration.version, migration.name));
        let transaction = client.transaction().await?;
        transaction.batch_execute(migration.sql).await?;
        transaction.execute("INSERT INTO schema_migrations (version, name) VALUES ($1, $2)", &[&migration.version, &migration.name]).await?;
        transaction.commit().await?;
    }
    Ok(())
}

fn current(generation: u64) -> bool { state().generation == generation }

async fn attempt(generation: u64) {
    let (config, user) = pool_config().await;
    let target = format!("{user}@{}:{}/{}", config.host.clone().unwrap_or_default(), config.port.unwrap_or(5432), config.dbname.clone().unwrap_or_default());
    let connected: Result<(Pool, i32)> = async {
        let pool = config.create_pool(Some(Runtime::Tokio1), NoTls)?;
        let mut client = pool.get().await?;
        let version = run_migrations(&mut client).await?;
        drop(client);
        Ok((pool, version))
    }.await;
    if !current(generation) { return; }
    match connected {
        Ok((pool, version)) => {
            let listeners = { let mut state = state(); state.pool = Some(pool); state.retry_attempt = 0; state.listeners.clone() };
            log::success(&format!("postgres connected ({target}, schema v{version})"));
            integrations::set_postgres_status(true, "", version).await;
            for listener in listeners { listener().await; }
        }
        Err(error) => {
            let message = error_message(&error);
            integrations::set_postgres_status(false, &message, 0).await;
            // Postgres often starts after the backend - keep trying.
            schedule_retry(generation, &message);
        }
    }
}

fn schedule_retry(generation: u64, message: &str) {
    let (delay, attempt_number) = {
        let mut state = state();
        let delay = RETRY_DELAYS_SECONDS[state.retry_attempt.min(RETRY_DELAYS_SECONDS.len() - 1)];
        state.retry_attempt += 1;
        (delay, state.retry_attempt)
    };
    log::warn(&format!("postgres connect failed ({message}); retry {attempt_number} in {delay}s"));
    if attempt_number == 1 { log::notice("user database and money systems are unavailable until postgres is reachable (install: scripts/install_postgres.sh)"); }
    let task = runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(delay)).await;
        if current(generation) { attempt(generation).await; }
    });
    state().retry = Some(task.abort_handle());
}

async fn close() {
    let pool = { let mut state = state(); if let Some(retry) = state.retry.take() { retry.abort(); } state.pool.take() };
    if let Some(pool) = pool { pool.close(); }
}

/// TS `connectDatabase`: (re)connects with the current integration config. Failures are retried in
/// the background and reported through the integrations status.
pub async fn connect() {
    let generation = { let mut state = state(); state.generation += 1; state.retry_attempt = 0; state.generation };
    close().await;
    log::regular("connect postgres");
    attempt(generation).await;
}

pub fn register_apis() -> Result<(), String> {
    use crate::{abstracts::api::FnApi, server::apis::register};
    users::register_apis()?;
    currencies::register_apis()?;
    interaction_log::register_apis()?;
    register(FnApi::post("integrations/postgres/reconnect", "integrations_postgres_reconnect", |_| async move {
        connect().await;
        json!({"status": "okay", "postgres": integrations::safe().await["postgres"]})
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;

    #[test]
    fn the_latest_schema_version_is_the_last_migration() {
        assert_eq!(migrations::latest_version(), 6);
        let versions: Vec<i32> = migrations::MIGRATIONS.iter().map(|m| m.version).collect();
        assert_eq!(versions, [1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn an_unreachable_database_has_its_own_api_error() {
        assert_eq!(api_error(&anyhow!(Unavailable), "x"), json!({"error": "the database is not reachable - retrying automatically"}));
        assert_eq!(api_error(&anyhow!("boom"), "x"), json!({"error": "boom"}));
    }

    #[test]
    fn timestamps_are_js_iso_strings() {
        assert_eq!(timestamp(DateTime::from_timestamp_millis(1_700_000_000_123).unwrap()), json!("2023-11-14T22:13:20.123Z"));
    }

    #[test]
    fn database_env_settings_are_used_unless_an_integration_value_exists() {
        let file_settings = std::collections::BTreeMap::from([
            ("host".to_owned(), "db.example.test".to_owned()),
            ("port".to_owned(), "5433".to_owned()),
            ("database".to_owned(), "streambot_dev".to_owned()),
            ("user".to_owned(), "streambot".to_owned()),
            ("password".to_owned(), "secret".to_owned()),
        ]);

        let (config, user) = pool_config_from(&json!({}), Some(&file_settings));
        assert_eq!(config.host.as_deref(), Some("db.example.test"));
        assert_eq!(config.port, Some(5433));
        assert_eq!(config.dbname.as_deref(), Some("streambot_dev"));
        assert_eq!(user, "streambot");
        assert_eq!(config.password.as_deref(), Some("secret"));

        let (config, user) = pool_config_from(&json!({"host": "db.integration.test"}), Some(&file_settings));
        assert_eq!(config.host.as_deref(), Some("db.integration.test"));
        assert_eq!(user, "streambot");
    }
}
