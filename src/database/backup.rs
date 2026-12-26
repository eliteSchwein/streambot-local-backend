//! Export and restore of the whole user database as plain JSON (TS DatabaseBackupHelper):
//! independent of the PostgreSQL version and tools, and exchangeable with the TS backend.
//! The system backup/restore (system/backup.rs) puts the export into the
//! backup archive as `streambot-database.json` and calls `import` for the restore item `postgres_database`.
use super::{currencies, migrations, notify, query, rows_json, Client};
use crate::internal::log;
use anyhow::{bail, Result};
use serde_json::{json, Map, Value};

pub const BACKUP_FILE: &str = "streambot-database.json";
pub const RESTORE_KEY: &str = "postgres_database";

const FORMAT: &str = "streambot-database";
/// Insert order respects the foreign keys.
const TABLES: [&str; 7] = ["users", "currencies", "user_assets", "balances", "currency_transactions", "interaction_log", "variable_changes"];
/// Tables with a SERIAL id whose sequence must continue after the restored ids.
const SERIAL_TABLES: [&str; 5] = ["currencies", "user_assets", "currency_transactions", "interaction_log", "variable_changes"];
const INSERT_CHUNK: usize = 1_000;

/// Full export.
pub async fn export() -> Result<Value> {
    let mut tables = Map::new();
    for table in TABLES { tables.insert(table.to_owned(), Value::Array(query(&format!("SELECT * FROM {table}"), &[]).await?)); }
    Ok(json!({
        "format": FORMAT,
        "schema_version": migrations::latest_version(),
        "exported_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "tables": tables,
    }))
}

pub fn count_rows(backup: &Value) -> usize {
    backup["tables"].as_object().map_or(0, |tables| tables.values().filter_map(Value::as_array).map(Vec::len).sum())
}

/// TS `validateDatabaseBackup`.
pub fn validate(data: &Value) -> Result<()> {
    if data["format"] != FORMAT || !data["tables"].is_object() { bail!("not a streambot database backup"); }
    let version = data["schema_version"].as_i64().filter(|version| *version >= 1);
    let Some(version) = version else { bail!("database backup has no valid schema version") };
    if version > migrations::latest_version() as i64 {
        bail!("database backup is from a newer streambot (schema v{version}, this bot has v{}) - update the bot first", migrations::latest_version());
    }
    Ok(())
}

/// Replaces ALL user database data with the backup, in one transaction. Columns that no longer
/// exist are ignored, columns missing in older backups get their defaults.
pub async fn import(data: &Value) -> Result<Map<String, Value>> {
    if !super::is_ready() { bail!("the database is not reachable - cannot restore it"); }
    validate(data)?;
    let mut client: Client = super::connection().await?;
    let transaction = client.transaction().await?;
    transaction.batch_execute(&format!("TRUNCATE {} RESTART IDENTITY CASCADE", TABLES.join(", "))).await?;

    let mut counts = Map::new();
    for table in TABLES {
        let rows = data["tables"][table].as_array().cloned().unwrap_or_default();
        counts.insert(table.to_owned(), json!(rows.len()));
        if rows.is_empty() { continue; }
        let existing: Vec<String> = rows_json(&transaction, "SELECT column_name FROM information_schema.columns WHERE table_schema = current_schema() AND table_name = $1", &[&table]).await?
            .iter().filter_map(|row| row["column_name"].as_str().map(str::to_owned)).collect();
        let columns: Vec<&String> = existing.iter().filter(|column| rows.iter().any(|row| row.get(column.as_str()).is_some())).collect();
        if columns.is_empty() { continue; }
        let list = columns.iter().map(|column| format!("\"{column}\"")).collect::<Vec<_>>().join(", ");
        for chunk in rows.chunks(INSERT_CHUNK) {
            transaction.execute(&format!("INSERT INTO {table} ({list}) SELECT {list} FROM json_populate_recordset(NULL::{table}, $1::json)"), &[&Value::Array(chunk.to_vec())]).await?;
        }
    }
    for table in SERIAL_TABLES {
        transaction.batch_execute(&format!("SELECT setval(pg_get_serial_sequence('{table}', 'id'), COALESCE((SELECT MAX(id) FROM {table}), 0) + 1, false)")).await?;
    }
    transaction.commit().await?;

    currencies::reload().await?;
    notify::users_reset();
    log::regular(&format!("restored database backup from {}: {}", data["exported_at"].as_str().unwrap_or_default(),
        counts.iter().map(|(table, count)| format!("{table}={count}")).collect::<Vec<_>>().join(", ")));
    Ok(counts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_streambot_backups_of_known_versions_are_accepted() {
        assert!(validate(&json!({"format": "streambot-database", "schema_version": 2, "tables": {}})).is_ok());
        assert_eq!(validate(&json!({"format": "x", "tables": {}})).unwrap_err().to_string(), "not a streambot database backup");
        assert_eq!(validate(&json!({"format": "streambot-database", "tables": {}})).unwrap_err().to_string(), "database backup has no valid schema version");
        assert!(validate(&json!({"format": "streambot-database", "schema_version": 99, "tables": {}})).unwrap_err().to_string().contains("newer streambot"));
    }

    #[test]
    fn rows_are_counted_over_all_tables() {
        assert_eq!(count_rows(&json!({"tables": {"users": [1, 2], "balances": [3], "x": "no"}})), 3);
    }
}
