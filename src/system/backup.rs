//! Backup, restore and the system log download (TS BackupRestoreHelper and the webserver APIs
//! SystemBackupApi / SystemRestoreUploadApi / SystemLogDownloadApi). The backup is a tar.zst of the
//! config folder plus a manifest and the database export; a restore is staged first (the panel shows
//! what the archive holds), then applied for the selected items.
use crate::{abstracts::api::FnApi, config::file::config_root, database, internal::log, macros::js, server::{apis::register, registry}};
use axum::{body::Body, extract::{DefaultBodyLimit, Multipart, Query}, http::{header, StatusCode}, response::{IntoResponse, Response}, routing::{get, post}, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::HashMap, io::ErrorKind, path::{Path, PathBuf}, sync::{LazyLock, Mutex}};
use tokio::io::AsyncReadExt;

const RESTORE_PREFIX: &str = "streambot-restore-";
const BACKUP_PREFIX: &str = "streambot-backup-";
const BACKUP_MANIFEST: &str = "streambot-backup.json";
const BACKUP_CONFIG_ROOT: &str = "streambot";
const MAX_UPLOAD: u64 = 20 * 1024 * 1024 * 1024;

type Error = anyhow::Error;
type Res<T> = std::result::Result<T, Error>;

struct Staged {
    id: String,
    root: PathBuf,
    config_root: PathBuf,
    database_file: Option<PathBuf>,
    archive_name: String,
    created_at: String,
    options: Vec<Value>,
}

static STAGED: LazyLock<Mutex<HashMap<String, Staged>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn staged() -> std::sync::MutexGuard<'static, HashMap<String, Staged>> { STAGED.lock().unwrap_or_else(|e| e.into_inner()) }

fn timestamp_for_filename() -> String { chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true).replace([':', '.'], "-") }

fn temp_dir(prefix: &str) -> PathBuf { std::env::temp_dir().join(format!("{prefix}{}", uuid::Uuid::new_v4())) }

// --- archives ----------------------------------------------------------------------------------------

/// TS `isSafeArchiveEntry`: no absolute paths, no `..`.
fn is_safe_archive_entry(entry: &str) -> bool {
    if entry.is_empty() || entry.contains('\0') { return false; }
    let normalized = entry.replace('\\', "/");
    let bytes = normalized.as_bytes();
    if normalized.starts_with('/') || (bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/') { return false; }
    !normalized.split('/').any(|part| part == "..")
}

fn assert_no_symlinks(root: &Path) -> Res<()> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let path = entry?.path();
        let kind = std::fs::symlink_metadata(&path)?.file_type();
        if kind.is_symlink() { anyhow::bail!("symlinks are not supported in backup/restore: {}", path.display()); }
        if kind.is_dir() { assert_no_symlinks(&path)?; }
    }
    Ok(())
}

fn command_available(command: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| std::env::split_paths(&paths).any(|dir| {
        use std::os::unix::fs::PermissionsExt;
        dir.join(command).metadata().is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }))
}

fn require(command: &str) -> Res<()> {
    if command_available(command) { Ok(()) } else { anyhow::bail!("{command} is not installed; install the '{command}' package") }
}

async fn run_command(command: &str, args: &[&std::ffi::OsStr]) -> Res<String> {
    let output = tokio::process::Command::new(command).args(args).stdin(std::process::Stdio::null()).output().await?;
    if !output.status.success() { anyhow::bail!("{command} failed: {}", String::from_utf8_lossy(&output.stderr).trim()); }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Format { Zip, Tar, TarGz, TarXz, TarBz2, TarZst }

fn detect_format(filename: &str) -> Res<Format> {
    let name = filename.trim().to_lowercase();
    let ends = |suffixes: &[&str]| suffixes.iter().any(|suffix| name.ends_with(suffix));
    Ok(if ends(&[".tar.zst", ".tzst"]) { Format::TarZst }
    else if ends(&[".tar.gz", ".tgz"]) { Format::TarGz }
    else if ends(&[".tar.xz", ".txz"]) { Format::TarXz }
    else if ends(&[".tar.bz2", ".tbz2", ".tbz"]) { Format::TarBz2 }
    else if ends(&[".tar"]) { Format::Tar }
    else if ends(&[".zip"]) { Format::Zip }
    else { anyhow::bail!("unsupported restore archive; supported formats: .tar.zst, .tar, .tar.gz/.tgz, .tar.xz, .tar.bz2, .zip") })
}

fn os(text: &str) -> &std::ffi::OsStr { std::ffi::OsStr::new(text) }

async fn list_entries(archive: &Path, format: Format) -> Res<Vec<String>> {
    let output = if format == Format::Zip {
        require("unzip")?;
        run_command("unzip", &[os("-Z1"), archive.as_os_str()]).await?
    } else {
        require("tar")?;
        if format == Format::TarZst { require("zstd")?; }
        if format == Format::TarZst { run_command("tar", &[os("--zstd"), os("-tf"), archive.as_os_str()]).await? } else { run_command("tar", &[os("-tf"), archive.as_os_str()]).await? }
    };
    Ok(output.lines().filter(|line| !line.is_empty()).map(str::to_owned).collect())
}

async fn extract(archive: &Path, stage: &Path, format: Format) -> Res<()> {
    match format {
        Format::Zip => { run_command("unzip", &[os("-q"), archive.as_os_str(), os("-d"), stage.as_os_str()]).await?; }
        Format::TarZst => { run_command("tar", &[os("--zstd"), os("-xf"), archive.as_os_str(), os("-C"), stage.as_os_str()]).await?; }
        _ => { run_command("tar", &[os("-xf"), archive.as_os_str(), os("-C"), stage.as_os_str()]).await?; }
    }
    Ok(())
}

// --- backup --------------------------------------------------------------------------------------------

pub struct Backup { pub path: PathBuf, pub filename: String }

fn hostname() -> String { std::fs::read_to_string("/proc/sys/kernel/hostname").map(|name| name.trim().to_owned()).unwrap_or_default() }

/// TS `createBotBackup`.
pub async fn create_backup() -> Res<Backup> { create_backup_of(&config_root()).await }

async fn create_backup_of(config_dir: &Path) -> Res<Backup> {
    require("tar")?;
    require("zstd")?;
    std::fs::create_dir_all(config_dir)?;
    assert_no_symlinks(config_dir)?;

    let created_at = chrono::Utc::now();
    let work_dir = temp_dir(BACKUP_PREFIX);
    std::fs::create_dir_all(&work_dir)?;
    let archive = work_dir.join(format!("streambot-backup-{}.tar.zst", timestamp_for_filename()));

    // The user database lives in PostgreSQL. A backup without it is still useful: a failing export only warns.
    let mut with_database = false;
    if database::is_ready() {
        match database::backup::export().await {
            Ok(backup) => match std::fs::write(work_dir.join(database::backup::BACKUP_FILE), backup.to_string()) {
                Ok(()) => { with_database = true; log::regular(&format!("backup includes the database ({} rows)", database::backup::count_rows(&backup))); }
                Err(error) => log::warn(&format!("backup: database export failed, backing up without it: {error}")),
            },
            Err(error) => log::warn(&format!("backup: database export failed, backing up without it: {error:#}")),
        }
    } else {
        log::warn("backup: database is not reachable, backing up without it");
    }

    let manifest = json!({
        "format": "streambot-backup", "version": 1, "created_at": created_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "hostname": hostname(), "config_root": BACKUP_CONFIG_ROOT, "database": with_database,
    });
    std::fs::write(work_dir.join(BACKUP_MANIFEST), format!("{}\n", serde_json::to_string_pretty(&manifest)?))?;

    let parent = config_dir.parent().unwrap_or(Path::new("/"));
    let basename = config_dir.file_name().ok_or_else(|| anyhow::anyhow!("the config folder has no name"))?;
    let mut args = vec![os("--zstd"), os("-cf"), archive.as_os_str(), os("-C"), parent.as_os_str(), basename, os("-C"), work_dir.as_os_str(), os(BACKUP_MANIFEST)];
    if with_database { args.push(os(database::backup::BACKUP_FILE)); }
    if let Err(error) = run_command("tar", &args).await {
        let _ = std::fs::remove_dir_all(&work_dir);
        return Err(error);
    }
    log::regular(&format!("created streambot backup: {}", archive.display()));
    let filename = archive.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    Ok(Backup { path: archive, filename })
}

// --- restore: staging ----------------------------------------------------------------------------------

/// The restore item of a path inside the extracted config folder (TS `buildRestoreOption`).
fn build_option(config_root: &Path, relative: &Path) -> Res<Value> {
    let full = config_root.join(relative);
    let metadata = std::fs::symlink_metadata(&full)?;
    if metadata.file_type().is_symlink() { anyhow::bail!("symlinks are not supported in restore archives: {}", full.display()); }
    let name = relative.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let key = relative.components().map(|part| part.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/");
    if !metadata.is_dir() {
        return Ok(json!({"key": key, "name": name, "type": "file", "size_bytes": metadata.len(), "files": 1, "default_selected": true}));
    }
    let mut children = Vec::new();
    for entry in sorted_entries(&full)? {
        if entry.starts_with('.') { continue; }
        children.push(build_option(config_root, &relative.join(&entry))?);
    }
    let sum = |field: &str| children.iter().map(|child| child[field].as_u64().unwrap_or(0)).sum::<u64>();
    Ok(json!({"key": key, "name": name, "type": "directory", "size_bytes": sum("size_bytes"), "files": sum("files"), "default_selected": true, "children": children}))
}

/// Directory entry names, ordered like JS `localeCompare` for plain names (case-insensitive first).
fn sorted_entries(dir: &Path) -> Res<Vec<String>> {
    let mut names: Vec<String> = std::fs::read_dir(dir)?.filter_map(|entry| entry.ok().map(|entry| entry.file_name().to_string_lossy().into_owned())).collect();
    names.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| b.cmp(a)));
    Ok(names)
}

fn flatten(options: &[Value]) -> Vec<&Value> {
    let mut flat = Vec::new();
    for option in options {
        flat.push(option);
        if let Some(children) = option["children"].as_array() { flat.extend(flatten(children)); }
    }
    flat
}

fn summary(restore: &Staged) -> Value {
    let flat = flatten(&restore.options);
    json!({
        "restore_id": restore.id, "filename": restore.archive_name, "created_at": restore.created_at, "options": restore.options,
        "total_files": flat.iter().filter(|option| option["type"] == "file").count(),
        "total_size_bytes": restore.options.iter().map(|option| option["size_bytes"].as_u64().unwrap_or(0)).sum::<u64>(),
    })
}

/// TS `stageRestoreArchive`. The uploaded archive is deleted afterwards either way.
pub async fn stage_restore(archive: &Path, archive_name: &str) -> Res<Value> {
    let result = stage_inner(archive, archive_name).await;
    let _ = std::fs::remove_file(archive);
    result
}

async fn stage_inner(archive: &Path, archive_name: &str) -> Res<Value> {
    let format = detect_format(archive_name)?;
    let id = uuid::Uuid::new_v4().to_string();
    let stage_root = std::env::temp_dir().join(format!("{RESTORE_PREFIX}{id}"));
    std::fs::create_dir_all(&stage_root)?;
    match stage_into(archive, archive_name, format, id, stage_root.clone()).await {
        Ok(payload) => Ok(payload),
        Err(error) => { let _ = std::fs::remove_dir_all(&stage_root); Err(error) }
    }
}

async fn stage_into(archive: &Path, archive_name: &str, format: Format, id: String, stage_root: PathBuf) -> Res<Value> {
    let entries = list_entries(archive, format).await?;
    if entries.is_empty() { anyhow::bail!("restore archive is empty"); }
    if let Some(unsafe_entry) = entries.iter().find(|entry| !is_safe_archive_entry(entry)) { anyhow::bail!("unsafe path in restore archive: {unsafe_entry}"); }
    extract(archive, &stage_root, format).await?;
    assert_no_symlinks(&stage_root)?;

    let expected = stage_root.join(BACKUP_CONFIG_ROOT);
    let config_root = if expected.is_dir() { expected } else { stage_root.clone() };
    let mut options = Vec::new();
    for entry in sorted_entries(&config_root)? {
        // Of the dot files only the backend's own `.env` is offered.
        if entry == BACKUP_MANIFEST || entry == database::backup::BACKUP_FILE || (entry.starts_with('.') && entry != ".env") { continue; }
        options.push(build_option(&config_root, Path::new(&entry))?);
    }

    let database_file = stage_root.join(database::backup::BACKUP_FILE);
    let mut has_database = false;
    match std::fs::metadata(&database_file) {
        Ok(metadata) => {
            let checked = std::fs::read_to_string(&database_file).map_err(Error::from)
                .and_then(|text| serde_json::from_str::<Value>(&text).map_err(Error::from))
                .and_then(|backup| database::backup::validate(&backup).map(|()| backup));
            match checked {
                Ok(backup) => {
                    has_database = true;
                    options.push(json!({"key": database::backup::RESTORE_KEY, "name": "Database", "type": "file", "size_bytes": metadata.len(), "files": database::backup::count_rows(&backup), "default_selected": true}));
                }
                Err(error) => log::warn(&format!("restore: database in backup is unusable: {error:#}")),
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => log::warn(&format!("restore: database in backup is unusable: {error}")),
    }
    if options.is_empty() { anyhow::bail!("restore archive does not contain any restorable files"); }

    let restore = Staged { id: id.clone(), root: stage_root, config_root, database_file: has_database.then_some(database_file), archive_name: archive_name.to_owned(),
        created_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true), options };
    let payload = summary(&restore);
    staged().insert(id.clone(), restore);
    registry::notify("notify_restore_ready", payload.clone());
    log::regular(&format!("staged streambot restore {id} from {archive_name}"));
    Ok(payload)
}

/// TS `getStagedRestore`.
pub fn staged_restore(id: &str) -> Option<Value> { staged().get(id).map(summary) }

// --- restore: apply ----------------------------------------------------------------------------------------

/// TS `validateRestoreSelection`: only known items; a selected directory covers its descendants.
fn validate_selection(restore: &Staged, selected: &Value) -> Res<Vec<String>> {
    let all = flatten(&restore.options);
    let kind_of = |key: &str| all.iter().find(|option| option["key"] == key).map(|option| option["type"].as_str().unwrap_or_default().to_owned());
    let requested: Vec<String> = match selected.as_array() {
        Some(list) => list.iter().map(|value| js::to_string(value).replace('\\', "/").trim_matches('/').to_owned()).collect(),
        None => restore.options.iter().map(|option| js::to_string(&option["key"])).collect(),
    };
    let mut unique: Vec<String> = Vec::new();
    for key in requested { if !key.is_empty() && !unique.contains(&key) { unique.push(key); } }
    if unique.is_empty() { anyhow::bail!("at least one restore item must be selected"); }
    for key in &unique { if kind_of(key).is_none() { anyhow::bail!("unknown restore item: {key}"); } }
    // Explicit descendants of a selected directory are dropped: the same content is not copied twice.
    Ok(unique.iter().filter(|key| !unique.iter().any(|parent| parent != *key && key.starts_with(&format!("{parent}/")) && kind_of(parent).as_deref() == Some("directory"))).cloned().collect())
}

fn copy_recursive(source: &Path, target: &Path) -> Res<()> {
    if std::fs::symlink_metadata(source)?.is_dir() {
        std::fs::create_dir_all(target)?;
        for entry in std::fs::read_dir(source)? { let entry = entry?; copy_recursive(&entry.path(), &target.join(entry.file_name()))?; }
    } else {
        std::fs::copy(source, target)?;
    }
    Ok(())
}

/// TS `applyStagedRestore`: the database first (all-or-nothing, and the only part that can fail for
/// outside reasons), then the files into the config folder.
pub async fn apply_restore(id: &str, selected: &Value) -> Res<Value> { apply_restore_to(id, selected, &config_root()).await }

async fn apply_restore_to(id: &str, selected: &Value, config_dir: &Path) -> Res<Value> {
    let (keys, source_root, database_file) = {
        let staged = staged();
        let restore = staged.get(id).ok_or_else(|| anyhow::anyhow!("restore session not found or expired"))?;
        (validate_selection(restore, selected)?, restore.config_root.clone(), restore.database_file.clone())
    };
    std::fs::create_dir_all(config_dir)?;
    let mut restored: Vec<String> = Vec::new();

    if let Some(file) = database_file.filter(|_| keys.iter().any(|key| key == database::backup::RESTORE_KEY)) {
        database::backup::import(&serde_json::from_str(&std::fs::read_to_string(file)?)?).await?;
        restored.push(database::backup::RESTORE_KEY.to_owned());
    }

    for key in keys.iter().filter(|key| *key != database::backup::RESTORE_KEY) {
        // The keys come from the extracted tree; still, nothing may leave the config folder.
        if !is_safe_archive_entry(key) { anyhow::bail!("unsafe restore item: {key}"); }
        // A v0.0.1 backup only has `backend.env`, which is not read while `.env` exists.
        let replaces_env = key == "backend.env" && config_dir.join(".env").exists() && !source_root.join(".env").exists();
        let destination = if replaces_env { ".env" } else { key };
        let (source, target) = (source_root.join(key), config_dir.join(destination));
        if let Some(parent) = target.parent() { std::fs::create_dir_all(parent)?; }
        match std::fs::symlink_metadata(&target) {
            Ok(metadata) if metadata.is_dir() => std::fs::remove_dir_all(&target)?,
            Ok(_) => std::fs::remove_file(&target)?,
            Err(_) => {}
        }
        copy_recursive(&source, &target)?;
        restored.push(key.clone());
    }

    let payload = json!({"restore_id": id, "restored": restored, "restart_required": true});
    registry::notify("notify_restore_complete", payload.clone());
    cleanup_restore(id, false);
    log::regular(&format!("applied streambot restore {id}: {}", restored.join(", ")));
    Ok(payload)
}

/// TS `cleanupRestore`: drops the staged files; `true` when the session existed.
pub fn cleanup_restore(id: &str, emit_cancelled: bool) -> bool {
    let Some(restore) = staged().remove(id) else { return false };
    let _ = std::fs::remove_dir_all(&restore.root);
    if emit_cancelled { registry::notify("notify_restore_cancelled", json!({"restore_id": id})); }
    true
}

// --- system log ----------------------------------------------------------------------------------------------

async fn journal(args: &[&str]) -> Res<String> {
    let args: Vec<&std::ffi::OsStr> = args.iter().map(|arg| os(arg)).collect();
    run_command("journalctl", &args).await
}

fn has_entries(content: &str) -> bool { !content.trim().is_empty() && !content.contains("-- No entries --") }

const NO_BACKEND_ENTRIES: &str = "No backend journal entries were found for stream-overlord.service or streambot-backend.service in the current boot.\n";

/// The journal of the backend's user units: `(content, source)`.
async fn backend_journal() -> (String, &'static str) {
    for (label, unit) in [("_SYSTEMD_USER_UNIT=stream-overlord.service", "_SYSTEMD_USER_UNIT=stream-overlord.service"), ("_SYSTEMD_USER_UNIT=streambot-backend.service", "_SYSTEMD_USER_UNIT=streambot-backend.service")] {
        match journal(&[unit, "-b", "--no-pager"]).await {
            Ok(content) if has_entries(&content) => return (content, label),
            Ok(_) => {}
            Err(error) => log::warn(&format!("failed to read {label} journal: {error}")),
        }
    }
    (String::new(), "none")
}

fn log_section(title: &str, content: &str, detail: Option<&str>) -> String {
    let line = "=".repeat(80);
    let mut header = vec![line.clone(), title.to_owned()];
    if let Some(detail) = detail { header.push(detail.to_owned()); }
    header.push(line);
    header.push(String::new());
    format!("{}\n{}\n", header.join("\n"), content.trim_end())
}

/// TS `getCurrentSystemLog`: `(filename, content)`.
pub async fn current_system_log(scope: &str) -> Res<(String, String)> {
    let scope = if scope.is_empty() { "combined".to_owned() } else { scope.to_lowercase() };
    let (label, content) = match scope.as_str() {
        "system" => ("system".to_owned(), journal(&["-b", "--no-pager", "-o", "short-iso"]).await?),
        "user" => ("user".to_owned(), journal(&["--user", "-b", "--no-pager", "-o", "short-iso"]).await?),
        "backend" | "bot" => {
            let (content, _) = backend_journal().await;
            ("backend".to_owned(), if has_entries(&content) { content } else { NO_BACKEND_ENTRIES.to_owned() })
        }
        _ => {
            let system = journal(&["-b", "--no-pager", "-o", "short-iso"]).await.unwrap_or_else(|error| format!("Failed to read system journal: {error}\n"));
            let (content, source) = backend_journal().await;
            let backend = if has_entries(&content) { content } else { NO_BACKEND_ENTRIES.to_owned() };
            ("combined".to_owned(), [log_section("STREAMBOT / BACKEND LOG", &backend, Some(&format!("Source: {source}"))), String::new(), log_section("SYSTEM LOG - CURRENT BOOT", &system, None)].join("\n"))
        }
    };
    Ok((format!("streambot-{label}-log-{}.log", timestamp_for_filename()), content))
}

// --- APIs and routes -----------------------------------------------------------------------------------------

fn restore_id(data: &Value) -> String {
    [&data["restore_id"], &data["restoreId"]].into_iter().find(|value| !value.is_null()).map(|value| js::to_string(value).trim().to_owned()).unwrap_or_default()
}

pub fn register_apis() -> Result<(), String> {
    register(FnApi::post("system/restore/apply", "restore_apply", |data| async move {
        let id = restore_id(&data);
        if id.is_empty() { return json!({"error": "restore_id is required"}); }
        let items = if data["items"].is_null() { &data["selected"] } else { &data["items"] };
        match apply_restore(&id, items).await { Ok(result) => result, Err(error) => json!({"error": error.to_string()}) }
    }))?;
    register(FnApi::post("system/restore/cancel", "restore_cancel", |data| async move {
        let id = restore_id(&data);
        if id.is_empty() { return json!({"error": "restore_id is required"}); }
        json!({"restore_id": id, "cancelled": cleanup_restore(&id, true)})
    }))?;
    register(FnApi::post("system/restore/state", "restore_state", |data| async move {
        let id = restore_id(&data);
        if id.is_empty() { return json!({"error": "restore_id is required"}); }
        staged_restore(&id).unwrap_or_else(|| json!({"error": "restore session not found or expired"}))
    }))?;
    Ok(())
}

fn plain_error(status: StatusCode, message: &str) -> Response { (status, axum::Json(json!({"error": true, "message": message}))).into_response() }

/// Removes the backup's work folder once the download ended, however it ended.
struct Cleanup(PathBuf);
impl Drop for Cleanup { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }

async fn download_backup() -> Response {
    let backup = match create_backup().await { Ok(backup) => backup, Err(error) => return plain_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()) };
    let cleanup = Cleanup(backup.path.parent().map(Path::to_path_buf).unwrap_or_default());
    let (file, size) = match tokio::fs::File::open(&backup.path).await {
        Ok(file) => { let size = file.metadata().await.map(|meta| meta.len()).unwrap_or(0); (file, size) }
        Err(error) => return plain_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    };
    // Streamed in chunks: a backup holding the assets can be large.
    let stream = futures_util::stream::unfold((file, cleanup), |(mut file, cleanup)| async move {
        let mut buffer = vec![0u8; 64 * 1024];
        match file.read(&mut buffer).await {
            Ok(0) => None,
            Ok(read) => { buffer.truncate(read); Some((Ok::<_, std::io::Error>(buffer), (file, cleanup))) }
            Err(error) => Some((Err(error), (file, cleanup))),
        }
    });
    Response::builder().status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/zstd")
        .header(header::CONTENT_LENGTH, size.to_string())
        .header(header::CONTENT_DISPOSITION, format!("attachment; filename=\"{}\"", backup.filename.replace('"', "")))
        .header("X-Content-Type-Options", "nosniff")
        .body(Body::from_stream(stream)).unwrap_or_else(|error| plain_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()))
}

#[derive(Deserialize)]
struct LogQuery { scope: Option<String> }

async fn download_log(Query(query): Query<LogQuery>) -> Response {
    match current_system_log(query.scope.as_deref().unwrap_or("combined")).await {
        Ok((filename, content)) => ([(header::CONTENT_TYPE, "text/plain; charset=utf-8".to_owned()), (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{filename}\""))], content).into_response(),
        Err(error) => plain_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    }
}

fn upload_suffix(name: &str) -> String {
    let lower = name.to_lowercase();
    for suffix in [".tar.zst", ".tar.gz", ".tar.xz", ".tar.bz2"] { if lower.ends_with(suffix) { return suffix.to_owned(); } }
    Path::new(&lower).extension().map_or_else(|| ".archive".to_owned(), |extension| format!(".{}", extension.to_string_lossy()))
}

/// The upload of a restore archive: streamed to a temp file (an archive can be many GB), then staged.
async fn upload_restore(mut multipart: Multipart) -> Response {
    let failure = |message: String| (StatusCode::BAD_REQUEST, axum::Json(json!({"data": {"error": true, "message": message}, "status": 400}))).into_response();
    loop {
        let mut field = match multipart.next_field().await { Ok(Some(field)) => field, Ok(None) => return failure("restore archive is required".into()), Err(error) => return failure(error.to_string()) };
        if field.name() != Some("file") { continue; }
        let name = field.file_name().unwrap_or_default().to_owned();
        if detect_format(&name).is_err() { return failure("unsupported restore archive; use .tar.zst, .tar, .tar.gz/.tgz, .tar.xz, .tar.bz2, or .zip".into()); }
        let path = std::env::temp_dir().join(format!("streambot-restore-upload-{}{}", uuid::Uuid::new_v4(), upload_suffix(&name)));
        let written: std::io::Result<()> = async {
            let mut file = tokio::fs::File::create(&path).await?;
            let mut total = 0u64;
            while let Some(chunk) = field.chunk().await.map_err(std::io::Error::other)? {
                total += chunk.len() as u64;
                if total > MAX_UPLOAD { return Err(std::io::Error::other("restore archive is too large")); }
                tokio::io::AsyncWriteExt::write_all(&mut file, &chunk).await?;
            }
            Ok(())
        }.await;
        if let Err(error) = written { let _ = std::fs::remove_file(&path); return failure(error.to_string()); }
        return match stage_restore(&path, &name).await {
            Ok(payload) => axum::Json(json!({"data": payload, "status": 200})).into_response(),
            Err(error) => failure(error.to_string()),
        };
    }
}

/// The routes that are not plain JSON APIs.
pub fn routes() -> Router {
    Router::new()
        .route("/api/system/backup", get(|| async { download_backup().await }))
        .route("/api/system/log/download", get(download_log))
        .route("/api/system/log", get(download_log))
        .route("/api/system/restore", post(upload_restore).layer(DefaultBodyLimit::disable()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsafe_archive_entries_are_refused() {
        for entry in ["", "/etc/passwd", "a/../../b", "..", "C:/x", "a\\..\\b"] { assert!(!is_safe_archive_entry(entry), "{entry}"); }
        for entry in ["streambot/macros/a.json", "streambot-backup.json", "a..b/c"] { assert!(is_safe_archive_entry(entry), "{entry}"); }
    }

    #[test]
    fn archive_formats_follow_the_extension() {
        assert_eq!(detect_format("x.TAR.ZST").unwrap(), Format::TarZst);
        assert_eq!(detect_format("x.tgz").unwrap(), Format::TarGz);
        assert_eq!(detect_format("x.zip").unwrap(), Format::Zip);
        assert!(detect_format("x.rar").is_err());
        assert_eq!(upload_suffix("A.tar.gz"), ".tar.gz");
        assert_eq!(upload_suffix("a.ZIP"), ".zip");
    }

    #[test]
    fn log_sections_have_a_header() {
        let section = log_section("TITLE", "body\n\n", Some("Source: x"));
        assert!(section.starts_with(&"=".repeat(80)) && section.contains("\nTITLE\nSource: x\n") && section.ends_with("body\n"));
    }

    /// Backup of a temp config folder -> staged restore -> a partial apply into another folder.
    #[tokio::test]
    async fn a_backup_can_be_staged_and_restored_in_part() {
        if !command_available("tar") || !command_available("zstd") { eprintln!("tar/zstd missing: skipped"); return; }
        let base = std::env::temp_dir().join(format!("streambot-backup-test-{}", uuid::Uuid::new_v4()));
        let config = base.join("streambot");
        std::fs::create_dir_all(config.join("macros")).unwrap();
        std::fs::write(config.join("macros/a.json"), "{\"a\":1}").unwrap();
        std::fs::write(config.join("macros/b.json"), "{\"b\":1}").unwrap();
        std::fs::write(config.join("streambot-settings.json"), "{}").unwrap();
        std::fs::write(config.join(".env"), "[server]\n").unwrap();
        std::fs::write(config.join(".hidden"), "x").unwrap();
        std::fs::write(config.join("macros/.env"), "x").unwrap();

        let backup = create_backup_of(&config).await.unwrap();
        assert!(backup.filename.starts_with("streambot-backup-") && backup.filename.ends_with(".tar.zst"));
        let copy = base.join("upload.tar.zst");
        std::fs::copy(&backup.path, &copy).unwrap();
        let _ = std::fs::remove_dir_all(backup.path.parent().unwrap());

        let staged = stage_restore(&copy, "my backup.tar.zst").await.unwrap();
        assert!(!copy.exists(), "the uploaded archive is deleted");
        let id = staged["restore_id"].as_str().unwrap().to_owned();
        assert_eq!(staged["total_files"], 4);
        let keys: Vec<&str> = staged["options"].as_array().unwrap().iter().map(|option| option["key"].as_str().unwrap()).collect();
        assert_eq!(keys, vec![".env", "macros", "streambot-settings.json"]);
        assert_eq!(staged["options"][1]["children"][1]["key"], "macros/b.json");
        assert_eq!(staged_restore(&id).unwrap()["filename"], "my backup.tar.zst");

        let target = base.join("target");
        std::fs::create_dir_all(target.join("macros")).unwrap();
        std::fs::write(target.join("macros/old.json"), "old").unwrap();
        std::fs::write(target.join("streambot-settings.json"), "keep").unwrap();
        assert!(apply_restore_to(&id, &json!(["nope"]), &target).await.unwrap_err().to_string().contains("unknown restore item: nope"));
        // A selected folder covers its descendants; the other item stays untouched.
        let result = apply_restore_to(&id, &json!([".env", "macros", "macros/a.json"]), &target).await.unwrap();
        assert_eq!((result["restored"].clone(), result["restart_required"].clone()), (json!([".env", "macros"]), json!(true)));
        assert_eq!(std::fs::read_to_string(target.join(".env")).unwrap(), "[server]\n");
        assert_eq!(std::fs::read_to_string(target.join("macros/a.json")).unwrap(), "{\"a\":1}");
        assert!(!target.join("macros/old.json").exists(), "the folder is replaced");
        assert_eq!(std::fs::read_to_string(target.join("streambot-settings.json")).unwrap(), "keep");
        assert!(staged_restore(&id).is_none() && !cleanup_restore(&id, true));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn a_restored_backend_env_takes_effect_beside_an_env() {
        if !command_available("tar") || !command_available("zstd") { eprintln!("tar/zstd missing: skipped"); return; }
        let base = std::env::temp_dir().join(format!("streambot-backup-test-{}", uuid::Uuid::new_v4()));
        // (in the backup, in the target, expected in the target); `None` is a missing file.
        let cases = [
            ((None, Some("old")), (Some("new"), None), (Some("old"), None)),
            ((Some("env"), Some("old")), (Some("new"), None), (Some("env"), Some("old"))),
            ((None, Some("old")), (None, None), (None, Some("old"))),
        ];
        let write = |path: &Path, content: Option<&str>| if let Some(content) = content { std::fs::write(path, content).unwrap() };
        let read = |path: &Path| std::fs::read_to_string(path).ok();
        for (index, ((env, legacy), (target_env, target_legacy), (expected_env, expected_legacy))) in cases.into_iter().enumerate() {
            let (config, target) = (base.join(format!("{index}/streambot")), base.join(format!("{index}/target")));
            std::fs::create_dir_all(&config).unwrap();
            std::fs::create_dir_all(&target).unwrap();
            write(&config.join(".env"), env);
            write(&config.join("backend.env"), legacy);
            write(&target.join(".env"), target_env);
            write(&target.join("backend.env"), target_legacy);

            let backup = create_backup_of(&config).await.unwrap();
            let copy = base.join(format!("{index}/upload.tar.zst"));
            std::fs::copy(&backup.path, &copy).unwrap();
            let _ = std::fs::remove_dir_all(backup.path.parent().unwrap());
            let staged = stage_restore(&copy, "upload.tar.zst").await.unwrap();
            apply_restore_to(staged["restore_id"].as_str().unwrap(), &Value::Null, &target).await.unwrap();

            assert_eq!(read(&target.join(".env")).as_deref(), expected_env, "case {index}: .env");
            assert_eq!(read(&target.join("backend.env")).as_deref(), expected_legacy, "case {index}: backend.env");
        }
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn an_archive_with_an_escaping_path_is_not_staged() {
        if !command_available("tar") { eprintln!("tar missing: skipped"); return; }
        let base = std::env::temp_dir().join(format!("streambot-backup-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(base.join("inner")).unwrap();
        std::fs::write(base.join("inner/x"), "x").unwrap();
        let archive = base.join("evil.tar");
        let status = std::process::Command::new("tar").args(["-cf"]).arg(&archive).args(["--transform", "s,^inner/,../,", "-C"]).arg(&base).arg("inner/x").status().unwrap();
        assert!(status.success());
        let error = stage_restore(&archive, "evil.tar").await.unwrap_err().to_string();
        assert!(error.contains("unsafe path in restore archive"), "{error}");
        std::fs::remove_dir_all(&base).unwrap();
    }
}
