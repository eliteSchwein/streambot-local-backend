//! The `media` macro channel (TS MediaMacroTask): show/clear media in the overlay and run an ffmpeg edit on a media file.
use super::emit_asset_update;
use crate::{abstracts::macro_task::{MacroTask, TaskFuture, Variables}, internal::log, macros::{js, template}, overlay::assets as configs, server::registry};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

pub struct MediaMacroTask;

/// A picker value is a string or an object with `value`/`path`/`title` (TS `normalizePickerValue`).
fn picker_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.trim().to_owned(),
        Value::Object(map) => ["value", "path", "title"].iter().find_map(|key| map.get(*key).filter(|v| !v.is_null()).and_then(Value::as_str)).map(|text| text.trim().to_owned()).unwrap_or_default(),
        _ => String::new(),
    }
}

/// Shell-like splitting with quotes and backslash escapes (TS `parseFfmpegArguments`).
pub fn parse_arguments(input: &str) -> Result<Vec<String>, String> {
    let (mut result, mut current) = (Vec::new(), String::new());
    let (mut quote, mut escaped) = (None::<char>, false);
    for character in input.trim().chars() {
        if escaped { current.push(character); escaped = false; continue; }
        if character == '\\' { escaped = true; continue; }
        if let Some(open) = quote { if character == open { quote = None; } else { current.push(character); } continue; }
        if character == '\'' || character == '"' { quote = Some(character); continue; }
        if character.is_whitespace() { if !current.is_empty() { result.push(std::mem::take(&mut current)); } continue; }
        current.push(character);
    }
    if escaped { current.push('\\'); }
    if quote.is_some() { return Err("unterminated quote in ffmpeg arguments".into()); }
    if !current.is_empty() { result.push(current); }
    Ok(result)
}

/// An input is a media path or an absolute path inside `/tmp`.
fn resolve_input(value: &str, label: &str) -> Option<PathBuf> {
    if value.starts_with('/') {
        let normalized = normalize(Path::new(value));
        if normalized != Path::new("/tmp") && !normalized.starts_with("/tmp/") { log::warn(&format!("media ffmpeg absolute {label} must be inside /tmp: {}", normalized.display())); return None; }
        return Some(normalized);
    }
    match configs::resolve(value) { Ok(path) => Some(path), Err(error) => { log::warn(&format!("media ffmpeg invalid {label} path: {error}")); None } }
}

fn normalize(path: &Path) -> PathBuf {
    let mut clean = PathBuf::new();
    for part in path.components() {
        match part { std::path::Component::ParentDir => { clean.pop(); } std::path::Component::CurDir => {} other => clean.push(other) }
    }
    clean
}

fn valid_input_file(path: &Path, label: &str) -> bool {
    if !path.exists() { log::warn(&format!("media ffmpeg {label} file not found: {}", path.display())); return false; }
    if !path.is_file() { log::warn(&format!("media ffmpeg {label} is not a file: {}", path.display())); return false; }
    true
}

async fn run_ffmpeg(args: &[String]) -> bool {
    match tokio::process::Command::new("ffmpeg").args(args).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).output().await {
        Ok(output) if output.status.success() => true,
        Ok(output) => {
            log::warn(&format!("ffmpeg exited with status {}", output.status.code().map_or_else(|| "null".to_owned(), |code| code.to_string())));
            let details = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            if !details.is_empty() { log::warn(&details); }
            false
        }
        Err(error) => { log::warn(&format!("ffmpeg failed to start: {error}")); false }
    }
}

fn pick<'a>(data: &'a Value, options: &'a Value, key: &str) -> Value {
    data.get(key).filter(|v| !v.is_null()).or_else(|| options.get(key).filter(|v| !v.is_null())).cloned().unwrap_or(Value::Null)
}

fn show_media(data: &Value) {
    let options = if data["options"].is_object() { data["options"].clone() } else { json!({}) };
    let path = picker_value(&if data["path"].is_null() { options["path"].clone() } else { data["path"].clone() });
    if path.is_empty() { log::warn("media show_media requires path"); return; }
    let mut payload = Map::new();
    payload.insert("media".into(), json!("show_media"));
    if let Some(options) = options.as_object() { payload.extend(options.clone()); }
    payload.insert("target".into(), { let target = pick(data, &options, "target"); if target.is_null() { json!("default") } else { target } });
    payload.insert("path".into(), json!(path));
    // Undefined values are left out of the JSON in TS; null stands for them here.
    for key in ["type", "clearOnEmpty", "autoplay", "loop", "muted", "controls"] {
        let value = pick(data, &options, key);
        if value.is_null() { payload.remove(key); } else { payload.insert(key.into(), value); }
    }
    registry::notify("notify_media_update", Value::Object(payload));
}

async fn ffmpeg(data: &Value, variables: &Variables) {
    let context = |variables: &Variables| { let mut all = data.as_object().cloned().unwrap_or_default(); all.extend(variables.snapshot()); all.insert("variables".into(), variables.to_value()); Value::Object(all) };
    let render = |value: &Value| template::fill(&if value.is_null() { String::new() } else { js::to_string(value) }, &context(variables)).trim().to_owned();
    let first = |keys: &[&str]| keys.iter().find_map(|key| data.get(*key).filter(|v| !v.is_null())).cloned().unwrap_or(Value::Null);

    let configured_input = render(&data["input"]);
    let filename = Path::new(&render(&first(&["output_filename", "filename"]))).file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let filter_inputs = first(&["filter_inputs", "filterInputs"]);
    let filter_inputs = filter_inputs.as_array().cloned().unwrap_or_default();
    let result_variable = js::to_string(&if data["result_variable"].is_null() { json!("") } else { data["result_variable"].clone() }).trim().to_owned();
    let temporary = data["temporary_file"] == json!(true) || data["temporaryFile"] == json!(true);

    if configured_input.is_empty() { log::warn("media ffmpeg requires input"); return; }
    if filename.is_empty() || filename == "." || filename == ".." { log::warn("media ffmpeg requires output filename"); return; }
    if result_variable.is_empty() { log::warn("media ffmpeg requires result_variable"); return; }

    let Some(input) = resolve_input(&configured_input, "input").filter(|path| valid_input_file(path, "input")) else { return };

    for (index, entry) in filter_inputs.iter().enumerate() {
        let pick_text = |keys: &[&str]| keys.iter().find_map(|key| entry.get(*key).filter(|v| !v.is_null())).cloned().unwrap_or(Value::Null);
        let configured = render(&pick_text(&["path", "input", "file"]));
        let variable = js::to_string(&pick_text(&["variable", "key"])).trim().to_owned();
        let variable = if variable == "null" { String::new() } else { variable };
        if configured.is_empty() { log::warn(&format!("media ffmpeg filter input {} requires path", index + 1)); return; }
        if variable.is_empty() { log::warn(&format!("media ffmpeg filter input {} requires variable", index + 1)); return; }
        let label = format!("filter input {}", index + 1);
        let Some(resolved) = resolve_input(&configured, &label).filter(|path| valid_input_file(path, &label)) else { return };
        variables.set(variable, json!(resolved.to_string_lossy()));
    }

    let output = if temporary { PathBuf::from("/tmp").join(&filename) } else {
        let folder = render(&first(&["output_folder", "folder"])).replace('\\', "/");
        match configs::resolve(&format!("{folder}/{filename}")) { Ok(path) => path, Err(error) => { log::warn(&format!("media ffmpeg invalid output path: {error}")); return; } }
    };
    if let Some(parent) = output.parent() {
        if let Err(error) = std::fs::create_dir_all(parent) { log::warn(&format!("media ffmpeg failed to create output folder: {error}")); return; }
    }
    let custom = match parse_arguments(&render(&data["arguments"])) { Ok(arguments) => arguments, Err(error) => { log::warn(&format!("media ffmpeg invalid arguments: {error}")); return; } };

    let args: Vec<String> = [vec!["-y".to_owned(), "-i".into(), input.to_string_lossy().into_owned()], custom, vec![output.to_string_lossy().into_owned()]].concat();
    log::regular(&format!("ffmpeg {} -> {}", input.display(), output.display()));
    if !run_ffmpeg(&args).await { return; }
    variables.set(result_variable.clone(), json!(output.to_string_lossy()));
    if !temporary { emit_asset_update().await; }
    log::regular(&format!("media ffmpeg {result_variable}={}", output.display()));
}

impl MacroTask for MediaMacroTask {
    fn channel(&self) -> &'static str { "media" }
    fn handle<'a>(&'a self, method: &'a str, data: Value, variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            log::regular(&format!("trigger media: {method}"));
            match method {
                "show_media" => show_media(&data),
                "clear_media" => registry::notify("notify_media_update", json!({"media": "clear_media", "target": if data["target"].is_null() { json!("default") } else { data["target"].clone() }})),
                "ffmpeg" => ffmpeg(&data, variables).await,
                other => log::warn(&format!("invalid media method: {other}")),
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffmpeg_arguments_are_split_like_a_shell() {
        assert_eq!(parse_arguments(r#"-vf "scale=1280:-1" -an  'a b' c\ d"#).unwrap(), vec!["-vf", "scale=1280:-1", "-an", "a b", "c d"]);
        assert_eq!(parse_arguments("  ").unwrap(), Vec::<String>::new());
        assert_eq!(parse_arguments("a\\").unwrap(), vec!["a\\"]);
        assert_eq!(parse_arguments("'open").unwrap_err(), "unterminated quote in ffmpeg arguments");
    }

    #[test]
    fn picker_values_are_text_or_objects() {
        assert_eq!((picker_value(&json!(" a.mp4 ")), picker_value(&json!({"path": "b"})), picker_value(&json!({"value": "c", "path": "d"})), picker_value(&json!(5))), ("a.mp4".into(), "b".into(), "c".into(), String::new()));
    }

    #[test]
    fn absolute_inputs_must_live_in_tmp() {
        assert_eq!(resolve_input("/tmp/a/../b.mp4", "input"), Some(PathBuf::from("/tmp/b.mp4")));
        assert_eq!(resolve_input("/etc/passwd", "input"), None);
        assert_eq!(resolve_input("/tmp/../etc/passwd", "input"), None);
    }
}
