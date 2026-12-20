//! Managing the command files from the panel (TS TwitchCommands.ts: list/read/edit/delete/move/upload).
//! Paths are relative to the `commands` folder and can never leave it.
use super::config::{self, command_name, normalize_array, normalize_boolean, normalize_list_mode, normalize_single_use, normalize_string, normalize_user_name, pick, ListMode, SingleUse};
use crate::{config::file::{config_root, get_config_files}, internal::log, server::registry};
use anyhow::{anyhow, bail, Context as _, Result};
use serde_json::{json, Map, Value};
use std::{fs, path::{Path, PathBuf}};

const EXTENSIONS: &[&str] = &["yaml", "yml", "json"];

pub fn directory() -> PathBuf { config_root().join("commands") }

fn is_command_file(path: &Path) -> bool {
    path.extension().and_then(|extension| extension.to_str()).is_some_and(|extension| EXTENSIONS.contains(&extension.to_lowercase().as_str()))
}

/// TS `normalizeCommandPath`: `a/./b//c` -> `a/b/c`, `""`/`.` -> `""`; walking out of the folder is an error.
pub fn normalize_path(input: &str) -> Result<String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in input.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|last| *last != "..") => { parts.pop(); }
            other => parts.push(other),
        }
    }
    if parts.contains(&"..") { bail!("invalid command path"); }
    Ok(parts.join("/"))
}

/// TS `sanitizeCommandFileName`.
fn sanitize_file_name(name: &str) -> String {
    let mut result = String::new();
    let mut in_run = false;
    for ch in name.trim().chars() {
        let separator = ch == '/' || ch == '\\';
        if separator || !(ch.is_alphanumeric() || matches!(ch, '_' | '.' | '-')) {
            if !in_run { result.push('_'); }
            in_run = true;
        } else {
            result.push(ch);
            in_run = false;
        }
    }
    let result = result.trim_start_matches('.').to_owned();
    if result.is_empty() { "command".to_owned() } else { result }
}

/// TS `parseCommandConfigContent`.
fn parse_content(path: &Path, content: &str) -> Result<Value> {
    if path.extension().and_then(|extension| extension.to_str()).is_some_and(|extension| extension.eq_ignore_ascii_case("json")) {
        return Ok(serde_json::from_str(content)?);
    }
    Ok(match serde_saphyr::from_str::<Value>(content)? { Value::Null => json!({}), value => value })
}

/// TS `normalizeCommandConfigForSave`.
fn normalize_for_save(path: &Path, config: &Value) -> Result<Value> {
    let Some(source) = config.as_object() else { bail!("command file must contain a mapping") };
    let name = command_name(config, path).unwrap_or_default();
    let mut result = source.clone();
    result.shift_remove("message");
    let users: Vec<Value> = normalize_array(pick(config, &["users", "user_list", "userList"])).iter().map(normalize_user_name).filter(|user| !user.is_empty()).map(Value::String).collect();
    result.insert("name".into(), Value::String(name));
    result.insert("enabled".into(), json!(source.get("enabled") != Some(&Value::Bool(false))));
    result.insert("single_use".into(), json!(match normalize_single_use(pick(config, &["single_use", "singleUse"])) { SingleUse::User => "user", SingleUse::Global => "global", SingleUse::None => "none" }));
    result.insert("user_list_mode".into(), json!(match normalize_list_mode(pick(config, &["user_list_mode", "userListMode"])) { ListMode::Blacklist => "blacklist", ListMode::Whitelist => "whitelist", ListMode::None => "none" }));
    result.insert("users".into(), Value::Array(users));
    for key in ["bypass_interaction_queue", "strip_emotes", "strip_urls"] { result.insert(key.into(), json!(normalize_boolean(&source.get(key).cloned().unwrap_or(Value::Null)))); }
    for key in ["singleUse", "userListMode", "user_list", "userList"] { result.shift_remove(key); }
    for key in ["macro", "asset"] {
        match normalize_string(&source.get(key).cloned().unwrap_or(Value::Null)).filter(|text| !text.is_empty()) {
            Some(text) => { result.insert(key.into(), Value::String(text)); }
            None => { result.shift_remove(key); }
        }
    }
    Ok(Value::Object(result))
}

/// The commands folder (or a stand-in for tests): path resolution and the plain file operations.
struct Folder(PathBuf);

impl Folder {
    fn resolve(&self, input: &str) -> Result<PathBuf> {
        fs::create_dir_all(&self.0)?;
        Ok(self.0.join(normalize_path(input)?))
    }

    fn relative(&self, path: &Path) -> String { path.strip_prefix(&self.0).unwrap_or(path).to_string_lossy().replace('\\', "/") }

    fn walk(&self, directory: &Path) -> Vec<PathBuf> {
        let Ok(entries) = fs::read_dir(directory) else { return Vec::new() };
        let mut files = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() { files.extend(self.walk(&path)); } else if path.is_file() && is_command_file(&path) { files.push(path); }
        }
        files.sort();
        files
    }

    /// TS `resolveExistingCommandFile`: the path itself, then with an extension added, then by command name.
    fn resolve_existing(&self, input: &str) -> Result<PathBuf> {
        if input.is_empty() { bail!("command path or name is required"); }
        let normalized = normalize_path(input)?;
        let direct = self.resolve(&normalized)?;
        if direct.exists() { return Ok(direct); }
        if Path::new(&normalized).extension().is_none() {
            for extension in EXTENSIONS {
                let path = self.resolve(&format!("{normalized}.{extension}"))?;
                if path.exists() { return Ok(path); }
            }
            for path in self.walk(&self.0) {
                let stem = path.file_stem().map(|stem| stem.to_string_lossy().into_owned());
                let configured = fs::read_to_string(&path).ok().and_then(|content| parse_content(&path, &content).ok()).and_then(|config| command_name(&config, &path));
                if configured.as_deref() == Some(normalized.as_str()) || stem.as_deref() == Some(normalized.as_str()) { return Ok(path); }
            }
        }
        bail!("command file not found")
    }

    /// TS `resolveEditableCommandFile`: an existing file, or where a new one would go.
    fn resolve_editable(&self, input: &str) -> Result<PathBuf> {
        if input.is_empty() { bail!("command path or name is required"); }
        if let Ok(path) = self.resolve_existing(input) { return Ok(path); }
        let normalized = normalize_path(input)?;
        if Path::new(&normalized).extension().is_none() { return self.resolve(&format!("{}.yaml", sanitize_file_name(&normalized))); }
        self.resolve(&normalized)
    }

    fn list(&self, input: &str) -> Result<Vec<Value>> {
        let directory = self.resolve(input)?;
        if !directory.exists() { return Ok(Vec::new()); }
        if !directory.is_dir() { bail!("command path is not a directory"); }
        let base = normalize_path(input)?;
        let mut entries: Vec<(bool, String)> = Vec::new();
        for entry in fs::read_dir(&directory)?.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if path.is_dir() { entries.push((true, name)); } else if path.is_file() && is_command_file(&path) { entries.push((false, name)); }
        }
        entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase()).then_with(|| a.1.cmp(&b.1))));
        Ok(entries.into_iter().map(|(directory, name)| {
            let mut entry = Map::new();
            entry.insert("path".into(), json!(if base.is_empty() { name.clone() } else { format!("{base}/{name}") }));
            entry.insert("type".into(), json!(if directory { "directory" } else { "file" }));
            if let (false, Some(extension)) = (directory, Path::new(&name).extension()) { entry.insert("extension".into(), json!(extension.to_string_lossy())); }
            entry.insert("name".into(), json!(name));
            // TS key order: name, path, type, extension.
            let mut ordered = Map::new();
            for key in ["name", "path", "type", "extension"] { if let Some(value) = entry.remove(key) { ordered.insert(key.into(), value); } }
            Value::Object(ordered)
        }).collect())
    }

    fn read(&self, input: &str) -> Result<Value> {
        let path = self.resolve_existing(input)?;
        if !path.is_file() { bail!("command file not found"); }
        if !is_command_file(&path) { bail!("unsupported command file type"); }
        Ok(json!({"path": self.relative(&path), "content": fs::read_to_string(&path)?}))
    }
}

// --- with the live folder: write through the config cache, then reload the commands ---------------

/// TS `setReloadUpdate`: panels show a spinner while the files change.
fn reload_update(finished: bool) { registry::notify("notify_reload_update", json!({"finished": finished})); }

async fn reload() { config::load_from_files().await; super::rebuild(); }

/// Runs a change between the two reload notifications; the second one is sent even on failure.
async fn changing<T>(action: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    reload_update(false);
    let result = action.await;
    reload_update(true);
    result
}

fn cache_path(relative: &str) -> PathBuf { Path::new("commands").join(relative) }

/// Drops cached copies of the config files below `path` (a file, or a folder of them).
async fn forget(folder: &Folder, path: &Path) {
    let files = if path.is_dir() { folder.walk(path) } else { vec![path.to_path_buf()] };
    for file in files {
        if let Err(error) = get_config_files().invalidate(cache_path(&folder.relative(&file))).await { log::warn(&format!("command cache invalidation failed: {error}")); }
    }
}

/// File system work off the async threads (PORTING.md rule 4).
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work).await.map_err(|error| anyhow!("file task failed: {error}"))?
}

pub async fn list(input: &str) -> Result<Value> {
    let input = input.to_owned();
    blocking(move || Ok(Value::Array(Folder(directory()).list(&input)?))).await
}

pub async fn read(input: &str) -> Result<Value> {
    let input = input.to_owned();
    blocking(move || Folder(directory()).read(&input)).await
}

async fn save(folder: &Folder, path: &Path, config: &Value) -> Result<()> {
    let relative = cache_path(&folder.relative(path));
    if !get_config_files().write_config(&relative, config.clone()).await.map_err(|error| anyhow!("{error}"))? { bail!("command file is empty"); }
    Ok(())
}

pub async fn edit(input: &str, content: &str) -> Result<Value> {
    changing(async {
        let folder = Folder(directory());
        let (input, content) = (input.to_owned(), content.to_owned());
        let (path, normalized) = blocking(move || {
            let folder = Folder(directory());
            let path = folder.resolve_editable(&input)?;
            if !is_command_file(&path) { bail!("command file must be .yaml, .yml or .json"); }
            if path.is_file() && content.trim().is_empty() { bail!("refusing to overwrite existing command with empty content"); }
            let normalized = normalize_for_save(&path, &parse_content(&path, &content)?)?;
            if let Some(parent) = path.parent() { fs::create_dir_all(parent)?; }
            Ok((path, normalized))
        }).await?;
        save(&folder, &path, &normalized).await?;
        reload().await;
        Ok(json!({"path": folder.relative(&path)}))
    }).await
}

pub async fn delete(input: &str) -> Result<Value> {
    changing(async {
        let folder = Folder(directory());
        let input = input.to_owned();
        let path = blocking({ let input = input.clone(); move || Folder(directory()).resolve_existing(&input) }).await?;
        let relative = folder.relative(&path);
        forget(&folder, &path).await;
        blocking(move || if path.is_dir() { Ok(fs::remove_dir_all(&path)?) } else { Ok(fs::remove_file(&path)?) }).await?;
        reload().await;
        Ok(json!({"path": relative}))
    }).await
}

pub async fn move_path(source: &str, target: &str) -> Result<Value> {
    changing(async {
        let folder = Folder(directory());
        let (source_input, target_input) = (source.to_owned(), target.to_owned());
        let (from, to) = blocking(move || {
            let folder = Folder(directory());
            let (from, to) = (folder.resolve(&source_input)?, folder.resolve(&target_input)?);
            if !from.exists() { bail!("source command path not found"); }
            if to.exists() { bail!("target command path already exists"); }
            if let Some(parent) = to.parent() { fs::create_dir_all(parent)?; }
            Ok((from, to))
        }).await?;
        forget(&folder, &from).await;
        blocking(move || fs::rename(&from, &to).context("move failed")).await?;
        reload().await;
        Ok(json!({"source": normalize_path(source)?, "target": normalize_path(target)?}))
    }).await
}

/// TS `addCommandFilesFromUpload`: `(file name, bytes)` pairs, saved normalized into `target_path`.
pub async fn upload(files: Vec<(String, Vec<u8>)>, target_path: &str) -> Result<Value> {
    changing(async {
        let folder = Folder(directory());
        let target_input = target_path.to_owned();
        let target = blocking(move || { let target = Folder(directory()).resolve(&target_input)?; fs::create_dir_all(&target)?; Ok(target) }).await?;
        let mut added = Vec::new();
        for (original, bytes) in files {
            let original_path = Path::new(&original);
            let extension = original_path.extension().map(|extension| format!(".{}", extension.to_string_lossy().to_lowercase())).unwrap_or_else(|| ".yaml".into());
            let stem = original_path.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
            let name = format!("{}{extension}", sanitize_file_name(&stem));
            if !EXTENSIONS.contains(&extension.trim_start_matches('.')) { bail!("unsupported command file type: {original}"); }
            let path = target.join(&name);
            let normalized = normalize_for_save(&path, &parse_content(&path, &String::from_utf8_lossy(&bytes))?)?;
            save(&folder, &path, &normalized).await?;
            added.push(json!({"name": name, "path": folder.relative(&path), "type": "file", "extension": extension.trim_start_matches('.')}));
        }
        reload().await;
        Ok(Value::Array(added))
    }).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_folder() -> Folder {
        let path = std::env::temp_dir().join(format!("streambot-commands-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        Folder(path)
    }

    #[test]
    fn paths_normalize_and_cannot_escape() {
        assert_eq!(normalize_path("a/./b//c").unwrap(), "a/b/c");
        assert_eq!(normalize_path("/a/b/").unwrap(), "a/b");
        assert_eq!(normalize_path(".").unwrap(), "");
        assert_eq!(normalize_path("a/../b").unwrap(), "b");
        assert!(normalize_path("../x").is_err() && normalize_path("a/../../x").is_err());
    }

    #[test]
    fn file_names_are_sanitized() {
        assert_eq!(sanitize_file_name(" my cmd!! "), "my_cmd_");
        assert_eq!(sanitize_file_name("a/b\\c"), "a_b_c");
        assert_eq!(sanitize_file_name("..hidden"), "hidden");
        assert_eq!(sanitize_file_name("äö-1.x"), "äö-1.x");
        assert_eq!(sanitize_file_name("..."), "command");
    }

    #[test]
    fn saving_normalizes_the_config() {
        let config = json!({"name": "hug", "message": "old", "singleUse": " User ", "userList": ["@Bob", " "], "macro": "  ", "asset": "'a'", "strip_urls": "yes", "extra": 1});
        let saved = normalize_for_save(Path::new("hug.yaml"), &config).unwrap();
        assert_eq!(saved, json!({"name": "hug", "extra": 1, "enabled": true, "single_use": "user", "user_list_mode": "none", "users": ["bob"],
            "bypass_interaction_queue": false, "strip_emotes": false, "strip_urls": true, "asset": "a"}));
        assert_eq!(saved["name"], "hug");
        let unnamed = normalize_for_save(Path::new("dir/other.yaml"), &json!({"enabled": false})).unwrap();
        assert_eq!((&unnamed["name"], &unnamed["enabled"]), (&json!("other"), &json!(false)), "the file name stands in for a missing name");
        assert!(normalize_for_save(Path::new("x.yaml"), &json!("text")).is_err());
    }

    #[test]
    fn content_parses_by_extension() {
        assert_eq!(parse_content(Path::new("a.yaml"), "name: x\nn: 1\n").unwrap(), json!({"name": "x", "n": 1}));
        assert_eq!(parse_content(Path::new("a.yml"), "# nothing\n").unwrap(), json!({}));
        assert_eq!(parse_content(Path::new("a.JSON"), "{\"a\": 2}").unwrap(), json!({"a": 2}));
        assert!(parse_content(Path::new("a.json"), "name: x").is_err());
    }

    #[test]
    fn listing_puts_folders_first_and_hides_other_files() {
        let folder = temp_folder();
        fs::create_dir_all(folder.0.join("zeta")).unwrap();
        fs::create_dir_all(folder.0.join("sub")).unwrap();
        for name in ["b.yaml", "A.yml", "c.json", "notes.txt"] { fs::write(folder.0.join(name), "x").unwrap(); }
        fs::write(folder.0.join("sub/in.yaml"), "x").unwrap();
        let top = folder.list("").unwrap();
        assert_eq!(top.iter().map(|entry| entry["name"].as_str().unwrap()).collect::<Vec<_>>(), ["sub", "zeta", "A.yml", "b.yaml", "c.json"]);
        assert_eq!(top[2], json!({"name": "A.yml", "path": "A.yml", "type": "file", "extension": "yml"}));
        assert_eq!(top[0]["extension"], Value::Null);
        assert_eq!(folder.list("sub").unwrap()[0]["path"], "sub/in.yaml");
        assert!(folder.list("missing").unwrap().is_empty());
        assert!(folder.list("b.yaml").is_err());
        fs::remove_dir_all(&folder.0).unwrap();
    }

    #[test]
    fn files_resolve_by_path_extension_or_command_name() {
        let folder = temp_folder();
        fs::create_dir_all(folder.0.join("group")).unwrap();
        fs::write(folder.0.join("hug.yaml"), "name: hug\n").unwrap();
        fs::write(folder.0.join("group/file_name.yml"), "name: renamed\n").unwrap();
        let relative = |input: &str| folder.resolve_existing(input).map(|path| folder.relative(&path));
        assert_eq!(relative("hug.yaml").unwrap(), "hug.yaml");
        assert_eq!(relative("hug").unwrap(), "hug.yaml");
        assert_eq!(relative("renamed").unwrap(), "group/file_name.yml", "found by the name inside the file");
        assert_eq!(relative("file_name").unwrap(), "group/file_name.yml", "or by file name");
        assert_eq!(relative("nope").unwrap_err().to_string(), "command file not found");
        assert_eq!(relative("").unwrap_err().to_string(), "command path or name is required");
        assert_eq!(folder.relative(&folder.resolve_editable("brand new!").unwrap()), "brand_new_.yaml");
        assert_eq!(folder.relative(&folder.resolve_editable("x/new.json").unwrap()), "x/new.json");
        assert_eq!(folder.read("hug").unwrap(), json!({"path": "hug.yaml", "content": "name: hug\n"}));
        fs::write(folder.0.join("group/readme.txt"), "x").unwrap();
        assert_eq!(folder.read("group/readme.txt").unwrap_err().to_string(), "unsupported command file type");
        fs::remove_dir_all(&folder.0).unwrap();
    }
}
