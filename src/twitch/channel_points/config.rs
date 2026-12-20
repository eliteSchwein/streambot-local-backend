//! Channel point config files (TS helper/ChannelPointHelper.ts: `channel_points/*.yaml`) and the panel's
//! file operations on them. The folder is flat; files are read and written directly (TS did not cache them).
use crate::{config::file::config_root, twitch::moderation::{first, number, text}};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Map, Value};
use std::{fs, path::{Path, PathBuf}};

const EXTENSIONS: &[&str] = &["yaml", "yml", "json"];

pub fn directory() -> PathBuf { config_root().join("channel_points") }

fn is_config_file(path: &Path) -> bool {
    path.extension().and_then(|extension| extension.to_str()).is_some_and(|extension| EXTENSIONS.contains(&extension.to_lowercase().as_str()))
}

fn name_of_file(path: &Path) -> String { path.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default() }

/// TS `normalizeChannelPointKey`
pub fn key(value: &str) -> String {
    let mut result = String::new();
    let mut in_run = false;
    for ch in value.trim().to_lowercase().chars() {
        let separator = ch.is_whitespace() || !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'));
        if separator {
            if !in_run { result.push('_'); }
            in_run = true;
        } else {
            result.push(ch);
            in_run = false;
        }
    }
    result.trim_matches('_').to_owned()
}

/// TS `normalizeChannelPointLookup`
pub fn lookup(value: &str) -> String { value.trim().to_lowercase() }

/// TS `coerceChannelPointBoolean`
pub fn coerce_boolean(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64() == Some(1.0),
        Some(Value::String(text)) => matches!(text.trim().to_lowercase().as_str(), "true" | "1" | "yes" | "on"),
        _ => false,
    }
}

/// `Number(value) || 0` of the first present value.
fn number_of(config: &Value, keys: &[&str]) -> f64 {
    number(first(config, keys).unwrap_or(&json!(0))).filter(|number| *number != 0.0).unwrap_or(0.0)
}

fn count_of(config: &Value, keys: &[&str]) -> i64 { number_of(config, keys).floor().max(0.0) as i64 }

/// TS `sanitizeChannelPointConfigFileName`
fn sanitize_file_name(name: &str) -> String {
    let mut result = String::new();
    let mut in_run = false;
    for ch in name.trim().chars() {
        if ch == '/' || ch == '\\' || !(ch.is_alphanumeric() || matches!(ch, '_' | '.' | '-')) {
            if !in_run { result.push('_'); }
            in_run = true;
        } else {
            result.push(ch);
            in_run = false;
        }
    }
    let result = result.trim_start_matches('.').to_owned();
    if result.is_empty() { "channel_point".into() } else { result }
}

/// TS `parseChannelPointConfigContent`
fn parse_content(path: &Path, content: &str) -> Result<Value> {
    if path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("json")) { return Ok(serde_json::from_str(content)?); }
    Ok(match serde_saphyr::from_str::<Value>(content)? { Value::Null => json!({}), value => value })
}

fn stringify(path: &Path, config: &Value) -> Result<String> {
    if path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("json")) { return Ok(format!("{}\n", serde_json::to_string_pretty(config)?)); }
    Ok(serde_saphyr::to_string(config)?)
}

/// Writes next to the target and renames over it, so readers never see half a file.
fn write_atomic(path: &Path, content: &str) -> Result<()> {
    let directory = path.parent().context("channel point file has no folder")?;
    fs::create_dir_all(directory)?;
    let temporary = directory.join(format!(".{}.tmp-{}", path.file_name().unwrap_or_default().to_string_lossy(), uuid::Uuid::new_v4().simple()));
    let result = (|| -> Result<()> {
        let mut file = fs::File::create(&temporary)?;
        std::io::Write::write_all(&mut file, content.as_bytes())?;
        file.sync_all()?;
        if let Ok(metadata) = fs::metadata(path) { fs::set_permissions(&temporary, metadata.permissions())?; }
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() { let _ = fs::remove_file(&temporary); }
    result
}

/// TS `normalizeChannelPointConfig`: the file's fields plus the normalized ones.
pub fn normalize(name: &str, config: &Value) -> Value {
    let label = match first(config, &["label", "name"]) { Some(label) => text(Some(label)), None => name.trim().to_owned() };
    let require_follower = coerce_boolean(first(config, &["require_follower", "requiresFollower"]));
    let minimum_follow_seconds = count_of(config, &["minimum_follow_seconds", "minimumFollowSeconds"]);
    let require_subscriber = coerce_boolean(first(config, &["require_subscriber", "requiresSubscriber"]));
    let minimum_sub_tier = number_of(config, &["minimum_sub_tier", "minimumSubTier"]);
    let minimum_sub_months = count_of(config, &["minimum_sub_months", "minimumSubMonths"]);
    let require_vip = coerce_boolean(first(config, &["require_vip", "requiresVip"]));
    let require_moderator = coerce_boolean(first(config, &["require_moderator", "requiresMod"]));
    let has_access_requirements = require_follower || minimum_follow_seconds > 0 || require_subscriber || minimum_sub_tier > 0.0 || minimum_sub_months > 0 || require_vip || require_moderator;

    let mut result = config.as_object().cloned().unwrap_or_default();
    let mut set = |key: &str, value: Value| { result.insert(key.to_owned(), value); };
    set("label", json!(label));
    set("name", json!(label));
    set("asset", json!(text(config.get("asset"))));
    set("macro", json!(text(config.get("macro"))));
    set("enable_default", json!(coerce_boolean(config.get("enable_default"))));
    // Access requirements need the redemption to stay open so a denied one can be refunded.
    set("auto_accept", json!(!has_access_requirements && coerce_boolean(config.get("auto_accept"))));
    set("strip_emotes", json!(coerce_boolean(config.get("strip_emotes"))));
    set("strip_urls", json!(coerce_boolean(config.get("strip_urls"))));
    set("input_required", json!(coerce_boolean(first(config, &["input_required", "inputRequired"]))));
    set("bypass_interaction_queue", json!(coerce_boolean(config.get("bypass_interaction_queue"))));
    set("require_follower", json!(require_follower));
    set("minimum_follow_seconds", json!(minimum_follow_seconds));
    set("require_subscriber", json!(require_subscriber));
    set("minimum_sub_tier", crate::twitch::commands::params::number_value(minimum_sub_tier));
    set("minimum_sub_months", json!(minimum_sub_months));
    set("require_vip", json!(require_vip));
    set("require_moderator", json!(require_moderator));
    Value::Object(result)
}

fn files_in(directory: &Path) -> Vec<PathBuf> {
    let _ = fs::create_dir_all(directory);
    let Ok(entries) = fs::read_dir(directory) else { return Vec::new() };
    entries.flatten().filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file())).map(|entry| entry.path()).filter(|path| is_config_file(path)).collect()
}

fn relative(directory: &Path, path: &Path) -> String { path.strip_prefix(directory).unwrap_or(path).to_string_lossy().replace('\\', "/") }

/// TS `loadChannelPointConfigs`: label -> config (with `file`), in file order. Broken files are skipped.
pub fn load(directory: &Path) -> Map<String, Value> {
    let mut configured = Map::new();
    let files = files_in(directory);
    crate::internal::log::regular(&format!("detect channel point config files: {}", files.len()));
    for path in files {
        let file = relative(directory, &path);
        let raw = match fs::read_to_string(&path).map_err(anyhow::Error::from).and_then(|content| parse_content(&path, &content)) {
            Ok(raw) => raw,
            Err(error) => { crate::internal::log::warn(&format!("failed to load channel point config file {file}:")); crate::internal::log::warn(&format!("{error:#}")); continue; }
        };
        let name = match first(&raw, &["label", "name"]) { Some(name) => text(Some(name)), None => name_of_file(&path) };
        if name.is_empty() { crate::internal::log::warn(&format!("skip channel point config {file}: missing label/name")); continue; }
        let mut config = normalize(&name, &raw);
        let label = config["label"].as_str().unwrap_or_default().to_owned();
        config["file"] = json!(file);
        crate::internal::log::regular(&format!("detected channel point config {label} from {file} (asset={}, macro={}, default={}, input={})",
            dash(&config["asset"]), dash(&config["macro"]), yes(&config["enable_default"]), yes(&config["input_required"])));
        configured.insert(label, config);
    }
    configured
}

fn dash(value: &Value) -> &str { value.as_str().filter(|text| !text.is_empty()).unwrap_or("-") }
fn yes(value: &Value) -> &'static str { if value == &json!(true) { "yes" } else { "no" } }

// --- file operations ---------------------------------------------------------------------------

/// TS `normalizeChannelPointConfigFileName`: a plain file name, no folders.
fn normalize_file_name(input: &str) -> Result<String> {
    let normalized = input.replace('\\', "/");
    let normalized = normalized.trim_start_matches('/');
    let normalized = normalized.strip_prefix("channel_points/").unwrap_or(normalized).trim();
    if normalized.is_empty() || normalized == "." || normalized == "channel_points" { return Ok(String::new()); }
    if normalized.contains('/') || normalized.contains("..") { bail!("folders are not supported for channel point configs"); }
    Ok(normalized.to_owned())
}

fn resolve(directory: &Path, input: &str) -> Result<PathBuf> {
    fs::create_dir_all(directory)?;
    let name = normalize_file_name(input)?;
    if name.is_empty() { return Ok(directory.to_path_buf()); }
    Ok(directory.join(name))
}

/// A file whose name or `label`/`name` is `name`.
fn find_by_name(directory: &Path, name: &str) -> Option<PathBuf> {
    files_in(directory).into_iter().find(|path| {
        let Ok(content) = fs::read_to_string(path) else { return false };
        let Ok(config) = parse_content(path, &content) else { return false };
        let configured = match first(&config, &["label", "name"]) { Some(label) => text(Some(label)), None => name_of_file(path) };
        // TS compared with ===: a non-string label never matched.
        let configured = first(&config, &["label", "name"]).is_none_or(Value::is_string).then_some(configured);
        configured.as_deref() == Some(name) || name_of_file(path) == name
    })
}

fn resolve_existing(directory: &Path, input: &str) -> Result<PathBuf> {
    if input.is_empty() { bail!("channel point config path or name is required"); }
    let name = normalize_file_name(input)?;
    let direct = resolve(directory, &name)?;
    if direct.exists() { return Ok(direct); }
    if Path::new(&name).extension().is_none() {
        for extension in EXTENSIONS {
            let candidate = resolve(directory, &format!("{name}.{extension}"))?;
            if candidate.exists() { return Ok(candidate); }
        }
        if let Some(found) = find_by_name(directory, &name) { return Ok(found); }
    }
    bail!("channel point config file not found")
}

fn resolve_editable(directory: &Path, input: &str) -> Result<PathBuf> {
    if input.is_empty() { bail!("channel point config path or name is required"); }
    if let Ok(path) = resolve_existing(directory, input) { return Ok(path); }
    let name = normalize_file_name(input)?;
    if Path::new(&name).extension().is_none() { return resolve(directory, &format!("{}.yaml", sanitize_file_name(&name))); }
    resolve(directory, &name)
}

/// TS `listChannelPointFiles`
pub fn list(directory: &Path) -> Vec<Value> {
    let mut files: Vec<(String, String)> = files_in(directory).iter().filter_map(|path| path.file_name().map(|name| name.to_string_lossy().into_owned()))
        .map(|name| { let extension = Path::new(&name).extension().map(|extension| extension.to_string_lossy().into_owned()).unwrap_or_default(); (name, extension) }).collect();
    files.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()).then(a.0.cmp(&b.0)));
    files.into_iter().map(|(name, extension)| json!({"name": name, "path": name, "type": "file", "extension": extension})).collect()
}

pub fn read(directory: &Path, input: &str) -> Result<Value> {
    let path = resolve_existing(directory, input)?;
    if !path.is_file() { bail!("channel point config file not found"); }
    if !is_config_file(&path) { bail!("unsupported channel point config file type"); }
    Ok(json!({"path": relative(directory, &path), "content": fs::read_to_string(&path)?}))
}

/// TS `normalizeChannelPointConfigContentForWrite`: the edited content with the panel's fields applied.
fn content_for_write(path: &Path, content: &str, patch: &Map<String, Value>) -> Result<String> {
    let raw = parse_content(path, content)?;
    let mut config = raw.as_object().cloned().unwrap_or_default();
    let has = |key: &str| patch.get(key).is_some();
    let patched = |key: &str| patch.get(key).cloned().unwrap_or(Value::Null);
    let trimmed = |key: &str| json!(text(Some(&patched(key))));
    if has("label") { config.insert("label".into(), trimmed("label")); }
    if has("name") { config.insert("name".into(), trimmed("name")); }
    if has("asset") { config.insert("asset".into(), trimmed("asset")); }
    if has("macro") { config.insert("macro".into(), trimmed("macro")); }
    if has("cost") { config.insert("cost".into(), crate::twitch::commands::params::number_value(number_of(&json!({"cost": patched("cost")}), &["cost"]))); }
    for key in ["enable_default", "auto_accept", "strip_emotes", "strip_urls", "input_required"] {
        if has(key) { config.insert(key.into(), json!(coerce_boolean(patch.get(key)))); }
    }
    if has("inputRequired") { config.insert("input_required".into(), json!(coerce_boolean(patch.get("inputRequired")))); }
    if config.contains_key("inputRequired") {
        let value = first(&Value::Object(config.clone()), &["input_required", "inputRequired"]).cloned();
        config.insert("input_required".into(), json!(coerce_boolean(value.as_ref())));
        config.shift_remove("inputRequired");
    }
    for key in ["enable_default", "auto_accept", "strip_emotes", "strip_urls", "input_required"] {
        let value = coerce_boolean(config.get(key));
        config.insert(key.into(), json!(value));
    }
    stringify(path, &Value::Object(config))
}

/// TS `editChannelPointFile` (writing only; the caller reloads).
pub fn edit(directory: &Path, input: &str, content: &str, patch: &Map<String, Value>) -> Result<Value> {
    let path = resolve_editable(directory, input)?;
    if !is_config_file(&path) { bail!("channel point config file must be .yaml, .yml or .json"); }
    write_atomic(&path, &content_for_write(&path, content, patch)?)?;
    Ok(json!({"path": relative(directory, &path)}))
}

/// The label a file stands for, for deleting its Twitch reward (TS `deleteChannelPointFile`).
pub fn label_of(directory: &Path, input: &str) -> (Option<PathBuf>, String) {
    let path = resolve_existing(directory, input).ok();
    let label = path.as_ref().and_then(|path| fs::read_to_string(path).ok().and_then(|content| parse_content(path, &content).ok()))
        .and_then(|config| first(&config, &["label", "name"]).map(|label| text(Some(label))))
        .unwrap_or_else(|| input.replace(".yaml", ""));
    (path, label)
}

pub fn remove(directory: &Path, path: Option<&Path>, input: &str) -> Value {
    if let Some(path) = path {
        if let Err(error) = fs::remove_file(path) { crate::internal::log::warn(&format!("failed to delete channel point config file {}: {error}", path.display())); }
    } else {
        crate::internal::log::warn(&format!("channel point config file not found: {input}"));
    }
    json!({"path": path.map(|path| relative(directory, path)).unwrap_or_default()})
}

/// TS `moveChannelPointFile`
pub fn rename(directory: &Path, source: &str, target: &str) -> Result<Value> {
    if source.is_empty() { bail!("source missing"); }
    if target.is_empty() { bail!("target missing"); }
    let from = resolve_existing(directory, source)?;
    let name = normalize_file_name(target)?;
    if name.is_empty() { bail!("target missing"); }
    let to = if Path::new(&name).extension().is_some() { resolve(directory, &name)? } else { resolve(directory, &format!("{}.yaml", sanitize_file_name(&name)))? };
    if to.exists() { bail!("target already exists"); }
    fs::rename(&from, &to).map_err(|error| anyhow!("move failed: {error}"))?;
    Ok(json!({"source": relative(directory, &from), "target": relative(directory, &to)}))
}

/// TS `addChannelPointFilesFromUpload`: files with another extension are ignored.
pub fn upload(directory: &Path, files: Vec<(String, Vec<u8>)>) -> Result<Vec<String>> {
    if files.is_empty() { bail!("no files uploaded"); }
    fs::create_dir_all(directory)?;
    let mut added = Vec::new();
    for (original, bytes) in files {
        let name = Path::new(&original).file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_else(|| "channel_point.yaml".into());
        if !is_config_file(Path::new(&name)) { continue; }
        let target = resolve(directory, &name)?;
        write_atomic(&target, &String::from_utf8_lossy(&bytes))?;
        added.push(relative(directory, &target));
    }
    Ok(added)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder() -> PathBuf {
        let path = std::env::temp_dir().join(format!("channel_points_test_{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn keys_and_booleans_follow_ts() {
        assert_eq!(key("  Wunsch Spiel!! "), "wunsch_spiel");
        assert_eq!(lookup(" ABC "), "abc");
        let yes = [json!(true), json!(1), json!("Yes"), json!(" on "), json!("1")];
        assert!(yes.iter().all(|value| coerce_boolean(Some(value))));
        let no = [json!(false), json!(0), json!(2), json!("no"), json!(null)];
        assert!(no.iter().all(|value| !coerce_boolean(Some(value))) && !coerce_boolean(None));
    }

    #[test]
    fn normalizing_keeps_unknown_fields_and_forces_the_queue_with_requirements() {
        let config = normalize("file_name", &json!({"cost": 50, "macro": " m ", "auto_accept": "true", "requiresMod": true, "minimumFollowSeconds": "3.9", "extra": 1}));
        assert_eq!((&config["label"], &config["name"], &config["macro"], &config["cost"], &config["extra"]), (&json!("file_name"), &json!("file_name"), &json!("m"), &json!(50), &json!(1)));
        assert_eq!((&config["auto_accept"], &config["require_moderator"], &config["minimum_follow_seconds"]), (&json!(false), &json!(true), &json!(3)), "access requirements keep redemptions open");
        let plain = normalize("x", &json!({"label": "Hug", "auto_accept": 1, "inputRequired": "yes"}));
        assert_eq!((&plain["label"], &plain["auto_accept"], &plain["input_required"], &plain["enable_default"]), (&json!("Hug"), &json!(true), &json!(true), &json!(false)));
    }

    #[test]
    fn files_are_loaded_listed_edited_moved_and_uploaded() {
        let directory = folder();
        write_atomic(&directory.join("b.yaml"), "label: Beta\nmacro: m\n").unwrap();
        write_atomic(&directory.join("a.json"), "{\"name\": \"Alpha\"}").unwrap();
        write_atomic(&directory.join("broken.yaml"), "label: [").unwrap();
        write_atomic(&directory.join("notes.txt"), "x").unwrap();

        let configured = load(&directory);
        assert_eq!(configured.keys().collect::<Vec<_>>().len(), 2);
        assert_eq!((configured["Beta"]["file"].clone(), configured["Alpha"]["macro"].clone()), (json!("b.yaml"), json!("")));
        assert_eq!(list(&directory).iter().map(|file| file["name"].as_str().unwrap().to_owned()).collect::<Vec<_>>(), ["a.json", "b.yaml", "broken.yaml"]);

        assert_eq!(read(&directory, "Beta").unwrap()["path"], "b.yaml", "found by label");
        assert_eq!(read(&directory, "b").unwrap()["path"], "b.yaml", "found by name without extension");
        assert!(read(&directory, "sub/b.yaml").is_err() && read(&directory, "missing").is_err() && read(&directory, "").is_err());

        let patch = json!({"cost": "75", "auto_accept": "yes", "macro": " other "}).as_object().cloned().unwrap();
        assert_eq!(edit(&directory, "b", "label: Beta\nmacro: m\nkeep: 1\n", &patch).unwrap(), json!({"path": "b.yaml"}));
        let saved = parse_content(Path::new("b.yaml"), &read(&directory, "b").unwrap()["content"].as_str().unwrap().to_owned()).unwrap();
        assert_eq!((&saved["cost"], &saved["macro"], &saved["auto_accept"], &saved["keep"], &saved["strip_urls"]), (&json!(75), &json!("other"), &json!(true), &json!(1), &json!(false)));
        assert_eq!(edit(&directory, "New One", "", &Map::new()).unwrap(), json!({"path": "New_One.yaml"}), "a new file gets a sanitized name");

        assert_eq!(rename(&directory, "a.json", "gamma").unwrap(), json!({"source": "a.json", "target": "gamma.yaml"}));
        assert!(rename(&directory, "gamma", "b.yaml").is_err() && rename(&directory, "", "x").is_err());

        let added = upload(&directory, vec![("up.yaml".into(), b"label: Up\n".to_vec()), ("skip.txt".into(), vec![])]).unwrap();
        assert_eq!(added, ["up.yaml"]);
        assert!(upload(&directory, vec![]).is_err());

        let (path, label) = label_of(&directory, "up");
        assert_eq!(label, "Up");
        assert_eq!(remove(&directory, path.as_deref(), "up")["path"], "up.yaml");
        assert!(read(&directory, "up").is_err());
        fs::remove_dir_all(&directory).unwrap();
    }
}
