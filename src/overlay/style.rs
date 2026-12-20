//! Custom overlay styles (TS OverlayStyleManagementHelper, `api/Overlay/OverlayCustomStyle*Api`,
//! `CustomStyleDownloadApi`, `CompiledCustomStyleDownloadApi`, `GET /custom.css`). Style files
//! (`.css`/`.scss`) live in `streambot-customization/styles`; `/custom.css` is all of them
//! compiled and joined. The fonts next to them are in `fonts.rs`.
//!
//! Deviation: SCSS is compiled by `grass` (a Rust Sass compiler) on a blocking thread instead of
//! dart-sass in a worker. The output matches dart-sass for the styles that were checked; the text of
//! a compile error differs.
use super::fonts;
use crate::{abstracts::api::{api_error, FnApi}, config::managed::write_atomic, macros::js, server::apis::register};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::{cmp::Ordering, path::{Path, PathBuf}, sync::Mutex};

#[cfg(not(test))]
pub fn customization_root() -> PathBuf { crate::config::file::config_root().join("streambot-customization") }

/// Tests never see the real config: they work in one temp folder.
#[cfg(test)]
pub fn customization_root() -> PathBuf {
    static ROOT: std::sync::LazyLock<PathBuf> = std::sync::LazyLock::new(|| std::env::temp_dir().join(format!("streambot-customization-test-{}", uuid::Uuid::new_v4())));
    ROOT.clone()
}

/// The test folders are shared by the style and font tests, so those run one after another.
#[cfg(test)]
pub(super) static TEST_SERIAL: std::sync::LazyLock<tokio::sync::Mutex<()>> = std::sync::LazyLock::new(Default::default);

pub fn styles_root() -> PathBuf { customization_root().join("styles") }
pub fn fonts_root() -> PathBuf { customization_root().join("fonts") }

/// Creates the folders and moves the legacy single `custom.scss` into `styles/`.
pub(super) fn ensure_directories() {
    let root = customization_root();
    for directory in [root.clone(), styles_root(), fonts_root()] { let _ = std::fs::create_dir_all(directory); }
    migrate_legacy(&root);
}

fn migrate_legacy(root: &Path) {
    let (source, mode_file) = (root.join("custom.scss"), root.join("mode.txt"));
    if !source.exists() { return; }
    let mode = std::fs::read_to_string(&mode_file).map_or("css", |text| if text.trim().eq_ignore_ascii_case("scss") { "scss" } else { "css" });
    let target = styles_root().join(format!("custom.{mode}"));
    if !target.exists() { let _ = std::fs::copy(&source, &target); }
    let _ = std::fs::remove_file(&source);
    let _ = std::fs::remove_file(&mode_file);
}

/// `localeCompare` as the sorted lists used it: case-insensitive first, lower case before upper case on ties.
pub(super) fn locale_cmp(a: &str, b: &str) -> Ordering { a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| b.cmp(a)) }

/// `localeCompare(..., {numeric: true, sensitivity: "base"})`: digit runs compare as numbers.
fn natural_cmp(a: &str, b: &str) -> Ordering {
    fn chunks(text: &str) -> Vec<(bool, String)> {
        let mut result: Vec<(bool, String)> = Vec::new();
        for ch in text.to_lowercase().chars() {
            let digit = ch.is_ascii_digit();
            match result.last_mut() { Some((is_digit, run)) if *is_digit == digit => run.push(ch), _ => result.push((digit, ch.to_string())) }
        }
        result
    }
    let (left, right) = (chunks(a), chunks(b));
    for ((a_digit, a_run), (b_digit, b_run)) in left.iter().zip(right.iter()) {
        let order = if *a_digit && *b_digit {
            let (a_trim, b_trim) = (a_run.trim_start_matches('0'), b_run.trim_start_matches('0'));
            a_trim.len().cmp(&b_trim.len()).then_with(|| a_trim.cmp(b_trim))
        } else { a_run.cmp(b_run) };
        if order != Ordering::Equal { return order; }
    }
    left.len().cmp(&right.len())
}

// ---- files ----------------------------------------------------------------------------------

/// TS `sanitizeStyleFileName`: only a file name, ending in `.css` or `.scss`.
fn sanitize_name(value: &str) -> Result<String> {
    let trimmed = value.trim();
    let name = trimmed.rsplit('/').next().unwrap_or("").to_owned();
    if name.is_empty() { bail!("style file name missing"); }
    let lower = name.to_lowercase();
    let stem = lower.strip_suffix(".scss").or_else(|| lower.strip_suffix(".css"));
    let valid = stem.is_some_and(|stem| !stem.is_empty() && stem.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | ' ' | '-')));
    if !valid { bail!("style file name must end in .css or .scss"); }
    Ok(name)
}

fn style_path(name: &str) -> Result<PathBuf> {
    ensure_directories();
    Ok(styles_root().join(sanitize_name(name)?))
}

fn is_scss(name: &str) -> bool { name.to_lowercase().ends_with(".scss") }

/// ISO time with milliseconds, like `Date.toISOString()`.
pub(super) fn iso(time: std::io::Result<std::time::SystemTime>) -> String {
    let time: chrono::DateTime<chrono::Utc> = time.unwrap_or(std::time::UNIX_EPOCH).into();
    time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn entry_of(path: &Path) -> Value {
    let metadata = std::fs::metadata(path).ok();
    let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    json!({"name": name, "path": name, "mode": if is_scss(&name) { "scss" } else { "css" },
        "size": metadata.as_ref().map_or(0, |data| data.len()), "modified": iso(metadata.ok_or_else(|| std::io::Error::other("no metadata")).and_then(|data| data.modified()))})
}

/// TS `listCustomStyles`.
pub fn list() -> Vec<Value> {
    ensure_directories();
    let mut names: Vec<String> = std::fs::read_dir(styles_root()).into_iter().flatten().flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| { let lower = name.to_lowercase(); lower.ends_with(".css") || lower.ends_with(".scss") })
        .collect();
    names.sort_by(|a, b| natural_cmp(a, b));
    names.iter().map(|name| entry_of(&styles_root().join(name))).collect()
}

/// TS `readCustomStyle`: the named style (an unknown one gives `file: null`), else the first.
fn read(name: Option<&str>) -> Result<Value> {
    ensure_directories();
    let styles = list();
    let selected = match name.filter(|name| !name.is_empty()) {
        Some(name) => { let wanted = sanitize_name(name)?; styles.into_iter().find(|style| style["path"] == wanted) }
        None => styles.into_iter().next(),
    };
    let Some(file) = selected else { return Ok(json!({"file": null, "content": ""})) };
    let content = std::fs::read_to_string(style_path(file["path"].as_str().unwrap_or_default())?)?;
    Ok(json!({"file": file, "content": content}))
}

// ---- compiling ------------------------------------------------------------------------------

/// TS `compileStyle`: CSS as it is, SCSS through Sass.
async fn compile(content: String, scss: bool) -> Result<String> {
    if !scss { return Ok(content); }
    let compiled = tokio::task::spawn_blocking(move || {
        let (styles, fonts, root) = (styles_root(), fonts_root(), customization_root());
        let options = grass::Options::default().style(grass::OutputStyle::Expanded).load_paths(&[styles.as_path(), root.as_path(), fonts.as_path()]);
        grass::from_string(content, &options).map_err(|error| error.to_string())
    }).await.map_err(|error| anyhow!("SCSS compilation failed: {error}"))?;
    compiled.map_err(|message| anyhow!("SCSS compilation failed: {message}"))
}

#[derive(Default)]
struct Cache { signature: String, css: String }

static CACHE: Mutex<Cache> = Mutex::new(Cache { signature: String::new(), css: String::new() });

fn cache() -> std::sync::MutexGuard<'static, Cache> { CACHE.lock().unwrap_or_else(|e| e.into_inner()) }

fn invalidate() { *cache() = Cache::default(); }

fn signature_of(entries: &[Value]) -> String {
    entries.iter().map(|entry| format!("{}:{}:{}", js::to_string(&entry["path"]), js::to_string(&entry["size"]), js::to_string(&entry["modified"]))).collect::<Vec<_>>().join("|")
}

/// TS `getCompiledCustomCss`: every style compiled and joined, cached until a file changes.
pub async fn compiled_css() -> Result<String> {
    ensure_directories();
    let entries = list();
    let signature = signature_of(&entries);
    if cache().signature == signature { return Ok(cache().css.clone()); }
    let mut chunks = Vec::new();
    for entry in &entries {
        let name = entry["name"].as_str().unwrap_or_default().to_owned();
        let content = std::fs::read_to_string(style_path(&name)?)?;
        let css = compile(content, is_scss(&name)).await?;
        chunks.push(format!("/* {name} */\n{}", css.trim()));
    }
    let css = chunks.join("\n\n");
    *cache() = Cache { signature: signature_of(&list()), css: css.clone() };
    Ok(css)
}

// ---- save and delete ------------------------------------------------------------------------

/// TS `saveCustomStyle`: compiled first, so a broken file never replaces a working one.
async fn save(name: &str, content: &str) -> Result<Value> {
    ensure_directories();
    let name = sanitize_name(name)?;
    compile(content.to_owned(), is_scss(&name)).await?;
    let path = style_path(&name)?;
    let content = content.to_owned();
    let target = path.clone();
    tokio::task::spawn_blocking(move || write_atomic(&target, &content)).await.map_err(|error| anyhow!("file task failed: {error}"))??;
    invalidate();
    Ok(json!({"status": "okay", "file": entry_of(&path), "files": list()}))
}

fn delete(name: &str) -> Result<Value> {
    let path = style_path(name)?;
    if !path.exists() { bail!("style file not found"); }
    std::fs::remove_file(&path)?;
    invalidate();
    Ok(json!({"status": "okay", "files": list()}))
}

fn is_present(name: &str) -> Result<bool> { Ok(style_path(&sanitize_name(name)?)?.exists()) }

// ---- APIs -----------------------------------------------------------------------------------

fn text(data: &Value, key: &str) -> String { data.get(key).filter(|value| !value.is_null()).map(js::to_string).unwrap_or_default() }

/// `{...result, extra}`: the result's fields first, as the object spread of the TS APIs.
fn merged(result: Result<Value>, extra: Vec<(&str, Value)>) -> Value {
    match result {
        Ok(Value::Object(mut fields)) => { for (key, value) in extra { fields.insert(key.to_owned(), value); } Value::Object(fields) }
        Ok(other) => other,
        Err(error) => api_error(error),
    }
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(work).await.expect("blocking task")
}

pub fn register_apis() -> std::result::Result<(), String> {
    register(FnApi::get("overlay/custom-style", "overlay_custom_style_get", |data| async move {
        let name = data.get("path").filter(|value| !value.is_null()).map(js::to_string);
        blocking(move || merged(read(name.as_deref()), vec![("files", Value::Array(list())), ("fonts", Value::Array(fonts::list())), ("generated_font_css", json!(fonts::generated_css()))])).await
    }))?;
    register(FnApi::get("overlay/custom-style/list", "overlay_custom_style_list", |_| async move {
        blocking(|| json!({"files": list(), "fonts": fonts::list(), "generated_font_css": fonts::generated_css()})).await
    }))?;
    register(FnApi::get("overlay/custom-style/save", "overlay_custom_style_save", |data| async move {
        let saved = save(&text(&data, "path"), &text(&data, "content")).await;
        blocking(move || merged(saved, vec![("fonts", Value::Array(fonts::list())), ("generated_font_css", json!(fonts::generated_css()))])).await
    }))?;
    register(FnApi::get("overlay/custom-style/delete", "overlay_custom_style_delete", |data| async move {
        let name = text(&data, "path");
        blocking(move || merged(delete(&name), vec![("generated_font_css", json!(fonts::generated_css()))])).await
    }))?;
    register(FnApi::post("overlay/custom-style/exists", "overlay_custom_style_exists", |data| async move {
        let name = text(&data, "name").trim().to_owned();
        if name.is_empty() { return api_error("custom style file name is required"); }
        blocking(move || match is_present(&name) { Ok(exists) => json!({"name": name, "exists": exists}), Err(error) => api_error(error) }).await
    }))?;
    register(FnApi::get("overlay/custom-style/download", "overlay_custom_style_download", |data| async move {
        let name = data.get("path").filter(|value| !value.is_null()).map(js::to_string);
        blocking(move || {
            let result = read(name.as_deref())?;
            let file = &result["file"];
            if file.is_null() { bail!("style file not found"); }
            Ok(json!({"filename": file["name"], "type": if file["mode"] == "scss" { "text/x-scss" } else { "text/css" }, "content": result["content"]}))
        }).await.unwrap_or_else(api_error)
    }))?;
    register(FnApi::get("overlay/custom-style/download-compiled", "overlay_custom_style_download_compiled", |_| async move {
        match compiled_css().await { Ok(content) => json!({"filename": "custom.css", "type": "text/css", "content": content}), Err(error) => api_error(error) }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::TEST_SERIAL as SERIAL;

    fn reset() {
        let _ = std::fs::remove_dir_all(customization_root());
        invalidate();
    }

    #[test]
    fn the_tests_never_use_the_real_config() {
        assert!(customization_root().starts_with(std::env::temp_dir()));
        assert!(!customization_root().to_string_lossy().contains(".config/streambot"));
    }

    #[test]
    fn file_names_are_checked() {
        assert_eq!(sanitize_name(" a b.SCSS ").unwrap(), "a b.SCSS");
        assert_eq!(sanitize_name("sub/dir/x.css").unwrap(), "x.css");
        assert_eq!(sanitize_name("").unwrap_err().to_string(), "style file name missing");
        for bad in ["x.txt", ".css", "x!.css", "../.scss", "x.css/"] { assert!(sanitize_name(bad).is_err(), "{bad}"); }
        assert_eq!(sanitize_name("a.css.scss").unwrap(), "a.css.scss");
    }

    #[test]
    fn numbers_sort_numerically() {
        let mut names = vec!["style10.css", "Style2.css", "style1.css", "a.css"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, ["a.css", "style1.css", "Style2.css", "style10.css"]);
    }

    #[tokio::test]
    async fn styles_are_saved_compiled_listed_and_deleted() {
        let _guard = SERIAL.lock().await;
        reset();
        assert_eq!(read(None).unwrap(), json!({"file": null, "content": ""}));
        let saved = save("b.scss", "$c: red;\n.a { .b { color: $c; } }").await.unwrap();
        assert_eq!((saved["status"].clone(), saved["file"]["mode"].clone(), saved["files"].as_array().unwrap().len()), (json!("okay"), json!("scss"), 1));
        assert!(saved["file"]["modified"].as_str().unwrap().ends_with('Z'));
        save("a.css", ".plain { x: y }").await.unwrap();
        assert_eq!(compiled_css().await.unwrap(), "/* a.css */\n.plain { x: y }\n\n/* b.scss */\n.a .b {\n  color: red;\n}");
        // an invalid file does not replace the working one
        let error = save("b.scss", ".a { color: ").await.unwrap_err().to_string();
        assert!(error.starts_with("SCSS compilation failed: "), "{error}");
        assert!(std::fs::read_to_string(styles_root().join("b.scss")).unwrap().contains("$c"));
        assert_eq!(read(Some("missing.css")).unwrap(), json!({"file": null, "content": ""}));
        assert!(read(Some("bad.txt")).is_err());
        assert_eq!(read(Some("a.css")).unwrap()["content"], ".plain { x: y }");
        assert!(is_present("a.css").unwrap() && !is_present("zzz.css").unwrap());
        assert_eq!(delete("a.css").unwrap()["files"].as_array().unwrap().len(), 1);
        assert_eq!(delete("a.css").unwrap_err().to_string(), "style file not found");
        assert_eq!(compiled_css().await.unwrap(), "/* b.scss */\n.a .b {\n  color: red;\n}");
        reset();
    }

    #[tokio::test]
    async fn scss_imports_find_the_other_styles() {
        let _guard = SERIAL.lock().await;
        reset();
        save("_vars.scss", "$main: blue;").await.unwrap();
        save("use.scss", "@import 'vars';\n.x { color: $main; }").await.unwrap();
        assert!(compiled_css().await.unwrap().contains("color: blue;"));
        reset();
    }

    #[tokio::test]
    async fn the_legacy_single_file_moves_into_the_styles_folder() {
        let _guard = SERIAL.lock().await;
        reset();
        std::fs::create_dir_all(customization_root()).unwrap();
        std::fs::write(customization_root().join("custom.scss"), ".legacy { a: b }").unwrap();
        std::fs::write(customization_root().join("mode.txt"), "css\n").unwrap();
        assert_eq!(list()[0]["name"], "custom.css");
        assert!(!customization_root().join("custom.scss").exists() && !customization_root().join("mode.txt").exists());
        reset();
    }
}
