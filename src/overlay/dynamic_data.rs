//! Dynamic data (TS `DynamicDataHelper.ts`): the names the overlay templates use (alert channels,
//! media/animation targets, timers, visible elements, variable keys), scanned from every `.html`
//! file below the overlay folder so the panels can suggest them. Published as
//! `notify_dynamic_data_update`; the last scan is kept in Redis (when it is the cache) as a warm start.
use crate::{cache, internal::{log, runtime}, server::registry};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::{collections::BTreeSet, path::Path, sync::{LazyLock, Mutex}};

const KEYS: [&str; 6] = ["alert_channels", "media_targets", "animation_targets", "timer_names", "visible_targets", "variable_keys"];
const REDIS_KEY: &str = "dynamic_data";

static DATA: Mutex<Option<Value>> = Mutex::new(None);

fn empty() -> Value { Value::Object(KEYS.iter().map(|key| ((*key).to_owned(), json!([]))).collect()) }

pub fn get() -> Value { DATA.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_else(empty) }

/// Trimmed, unique, and sorted like `localeCompare`: alphabetical without regard to case, lowercase first on ties.
fn normalized<'a>(values: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut values: Vec<String> = values.into_iter().map(str::trim).filter(|value| !value.is_empty()).map(str::to_owned).collect::<BTreeSet<_>>().into_iter().collect();
    values.sort_by_cached_key(|value| (value.to_lowercase(), value.chars().map(|ch| ch.is_uppercase()).collect::<Vec<_>>()));
    values
}

fn normalize_value(value: &Value) -> Value {
    Value::Object(KEYS.iter().map(|key| ((*key).to_owned(), json!(normalized(value[*key].as_array().into_iter().flatten().filter_map(Value::as_str))))).collect())
}

fn html_files(directory: &Path, files: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(directory) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else { continue };
        // Follows symlinks like `fs.readdir` + `isFile` does not: only real directories and files count.
        if kind.is_dir() { html_files(&path, files); }
        else if kind.is_file() && path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("html")) { files.push(path); }
    }
}

/// Every value of `attribute="..."` (or single quoted, or bare) in the text.
fn attribute_values<'a>(html: &'a str, attribute: &str) -> Vec<&'a str> {
    let Ok(pattern) = Regex::new(&format!(r#"(?i){}\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#, regex::escape(attribute))) else { return Vec::new() };
    pattern.captures_iter(html).filter_map(|found| found.get(1).or(found.get(2)).or(found.get(3))).map(|found| found.as_str()).collect()
}

/// `data-visible-name` and `id` of the elements that use the `visible` controller.
fn visible_targets(html: &str) -> Vec<String> {
    static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^!/?][^>]*>").unwrap());
    static ATTRIBUTE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"([^\s=/>]+)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#).unwrap());
    let mut targets = Vec::new();
    for tag in TAG.find_iter(html) {
        let attributes: Map<String, Value> = ATTRIBUTE.captures_iter(tag.as_str()).map(|found| (found[1].to_lowercase(), json!(found.get(2).or(found.get(3)).or(found.get(4)).map_or("", |value| value.as_str()).trim()))).collect();
        let text = |name: &str| attributes.get(name).and_then(Value::as_str).unwrap_or("").to_owned();
        if !text("data-controller").split_whitespace().any(|controller| controller.eq_ignore_ascii_case("visible")) { continue; }
        targets.extend([text("data-visible-name"), text("id")]);
    }
    targets
}

/// Scans every template below the root.
fn scan(root: &Path) -> Value {
    let mut files = Vec::new();
    html_files(root, &mut files);
    let mut found: [Vec<String>; 6] = Default::default();
    for file in files {
        let html = match std::fs::read(&file) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(error) => { log::warn(&format!("failed to read dynamic data template {}: {error}", file.display())); continue; }
        };
        for (index, attribute) in ["data-alert-channel", "data-media-target", "data-target", "data-timer-name"].into_iter().enumerate() {
            found[index].extend(attribute_values(&html, attribute).into_iter().map(str::to_owned));
        }
        found[4].extend(visible_targets(&html));
        found[5].extend(attribute_values(&html, "data-variable-key").into_iter().map(str::to_owned));
    }
    Value::Object(KEYS.iter().zip(found).map(|(key, values)| ((*key).to_owned(), json!(normalized(values.iter().map(String::as_str))))).collect())
}

fn publish() { registry::notify("notify_dynamic_data_update", json!({"dynamic_data": get()})); }

/// TS `loadRedisCache` + the first notify: the previous scan is shown until the new one is done.
pub async fn warm() {
    let Some(store) = cache::unprefixed_redis() else { return };
    let cached = match store.get(REDIS_KEY).await {
        Ok(Some(Value::String(raw))) => serde_json::from_str::<Value>(&raw).ok(),
        Ok(found) => found,
        Err(error) => { log::warn(&format!("loading dynamic data cache failed: {error}")); None }
    };
    if let Some(cached) = cached.filter(Value::is_object) {
        {
            let mut data = DATA.lock().unwrap_or_else(|e| e.into_inner());
            if data.is_some() { return; } // the scan was faster
            *data = Some(normalize_value(&cached));
        }
        publish();
    }
}

/// TS `refreshDynamicData`: scans the overlay folder again, keeps the result and publishes it.
pub async fn refresh() {
    log::regular("scan dynamic template data");
    let root = super::files::root();
    let Ok(data) = tokio::task::spawn_blocking(move || scan(&root)).await else { return };
    *DATA.lock().unwrap_or_else(|e| e.into_inner()) = Some(data.clone());
    if let Some(store) = cache::unprefixed_redis() {
        if let Err(error) = store.set(REDIS_KEY, data).await { log::warn(&format!("saving dynamic data cache failed: {error}")); }
    }
    publish();
}

/// Boot: the warm start from Redis. The scan itself comes with `files::emit_update`, which runs at boot and after every change of the overlay files.
pub fn init() { runtime::spawn(warm()); }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_trimmed_unique_and_sorted_like_locale_compare() {
        assert_eq!(normalized(["b", " a ", "B", "a", "", "  ", "_x", "C"]), ["_x", "a", "b", "B", "C"]);
    }

    #[test]
    fn the_templates_are_scanned_for_every_kind_of_name() {
        let root = std::env::temp_dir().join(format!("streambot-dynamic-data-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("sub/deep")).unwrap();
        std::fs::write(root.join("a.html"), r#"<div data-alert-channel="main" data-media-target='clip'  data-target = box data-timer-name="t1"></div>
            <span data-controller="css Visible" data-visible-name=" intro " id="x"></span><p data-controller="other" id="no"></p>
            <i data-variable-key="score"></i>"#).unwrap();
        std::fs::write(root.join("sub/deep/B.HTML"), r#"<b data-alert-channel="side" data-variable-key="score"></b><div data-controller="visible" id="only_id"></div>"#).unwrap();
        std::fs::write(root.join("sub/notes.txt"), "data-alert-channel=\"ignored\"").unwrap();
        let data = scan(&root);
        assert_eq!(data["alert_channels"], json!(["main", "side"]));
        assert_eq!(data["media_targets"], json!(["clip"]));
        assert_eq!(data["animation_targets"], json!(["box"]));
        assert_eq!(data["timer_names"], json!(["t1"]));
        assert_eq!(data["visible_targets"], json!(["intro", "only_id", "x"]));
        assert_eq!(data["variable_keys"], json!(["score"]));
        assert_eq!(scan(&root.join("missing")), empty());
        assert_eq!(normalize_value(&json!({"alert_channels": ["b", "a", 3]})), {let mut e = empty(); e["alert_channels"] = json!(["a", "b"]); e});
        std::fs::remove_dir_all(&root).unwrap();
    }
}
