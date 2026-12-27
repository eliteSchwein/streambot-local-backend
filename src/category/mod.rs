//! The category library (TS CategoryLibraryHelper, `api/CategoryLibrary/*`): one JSON file per Twitch
//! category (`category_library/<id>.json`) with cover, wallpaper, theme color, custom CSS, media
//! slots, OBS filters, channel point selectors and macros that run when the category becomes
//! (in)active. The active category drives the theme, the overlay media and the channel points.
//! Deviation: `notify_category_active` always carries the full payload (what TS sends to a fresh
//! client), so the snapshot a new client receives equals what the others have.
mod api;
mod remote;

use crate::{config::{file::config_root, managed::write_atomic, settings}, internal::{log, runtime}, macros::{self, js}, overlay::{assets, theme}, server::registry,
    twitch::{channel_points, TwitchClient}};
use anyhow::{anyhow, bail, Result};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::{collections::{BTreeMap, BTreeSet, HashMap}, path::{Path, PathBuf}, sync::{LazyLock, Mutex, MutexGuard}, time::SystemTime};

pub use api::register_apis;

type Categories = BTreeMap<String, Value>;

#[derive(Default)]
struct Library { loaded: bool, categories: Categories, active: String, media_targets: BTreeSet<String> }

static LIBRARY: LazyLock<Mutex<Library>> = LazyLock::new(Default::default);
/// `(modification time, size, encoded image)`
type EncodedImage = (SystemTime, u64, Value);
/// Encoded images per file, valid while the file keeps its size and modification time.
static ENCODED: LazyLock<Mutex<HashMap<PathBuf, EncodedImage>>> = LazyLock::new(Default::default);

fn root() -> PathBuf { config_root().join("category_library") }

fn library() -> MutexGuard<'static, Library> {
    let mut library = LIBRARY.lock().unwrap_or_else(|e| e.into_inner());
    if !library.loaded { load(&mut library); }
    library
}

fn library_settings() -> Value { settings::section("category_library") }

fn now() -> String { chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true) }

// ---- entries --------------------------------------------------------------------------------

/// TS `normalizeHexColor`: six hex digits, lower case, no `#`.
fn normalize_hex_color(value: Option<&Value>) -> Option<String> {
    let clean = value.filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default().trim().trim_start_matches('#').to_ascii_lowercase();
    (clean.len() == 6 && clean.chars().all(|c| c.is_ascii_hexdigit())).then_some(clean)
}

/// TS `safeCategoryId`: digits only.
fn safe_id(value: Option<&Value>) -> Result<String> {
    let id = value.filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default().trim().to_owned();
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) { bail!("category_id is invalid"); }
    Ok(id)
}

/// TS `normalizeChannelPointNames` / `normalizeMacroNames`: names (or `{name}` / `{label}`), without duplicates.
fn names(value: &Value, keys: &[&str]) -> Vec<Value> {
    let mut seen = BTreeSet::new();
    value.as_array().into_iter().flatten().filter_map(|item| {
        let name = match item { Value::String(name) => name.clone(), other => keys.iter().find_map(|key| other.get(*key).filter(|v| !v.is_null())).map(js::to_string).unwrap_or_default() };
        let name = name.trim().to_owned();
        (!name.is_empty() && seen.insert(name.to_lowercase())).then(|| json!(name))
    }).collect()
}

/// TS `sanitizeMediaEntry`: `{name, path}` of an existing image or video in the media folder.
fn sanitize_media(value: &Value, validate_slot: bool) -> Result<Value> {
    let path = value.get("path").filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default().replace('\\', "/").trim_start_matches('/').trim().to_owned();
    if path.is_empty() { bail!("custom media path is required"); }
    if !assets::resolve(&path)?.is_file() { bail!("custom media not found: {path}"); }
    if !assets::is_image(&path) && !assets::is_video(&path) { bail!("unsupported custom media: {path}"); }
    static UNUSUAL: LazyLock<Regex> = LazyLock::new(|| Regex::new("[^a-z0-9_-]+").unwrap());
    let raw = ["name", "target", "orientation"].iter().find_map(|key| value.get(*key).filter(|v| !v.is_null())).map(js::to_string).unwrap_or_default();
    let name = UNUSUAL.replace_all(&raw.trim().to_lowercase(), "-").into_owned();
    if name.is_empty() { bail!("custom media name is required"); }
    if validate_slot && !media_slots(&library_settings()).iter().any(|slot| slot["name"].as_str() == Some(name.as_str())) { bail!("unknown custom media slot: {name}"); }
    Ok(json!({"name": name, "path": path}))
}

fn media_slots(settings: &Value) -> Vec<Value> { settings["media_slots"].as_array().cloned().unwrap_or_default() }

/// TS `normalizeEntry`: `value` over `existing` over the defaults. Unset fields are left out.
fn normalize_entry(value: &Value, existing: Option<&Value>) -> Result<Value> {
    let defined = |key: &str| value.get(key).is_some();
    let pick = |key: &str| value.get(key).filter(|v| !v.is_null()).or_else(|| existing.and_then(|e| e.get(key)).filter(|v| !v.is_null())).cloned();
    let id = safe_id(value.get("category_id").filter(|v| !v.is_null()).or_else(|| value.get("categoryId").filter(|v| !v.is_null())).or_else(|| existing.and_then(|e| e.get("category_id"))))?;
    let mut entry = Map::new();
    let mut put = |key: &str, field: Option<Value>| { if let Some(field) = field { entry.insert(key.to_owned(), field); } };
    put("category_id", Some(json!(id)));
    let name = pick("name").map(|name| js::to_string(&name).trim().to_owned()).filter(|name| !name.is_empty()).unwrap_or_else(|| format!("Category {id}"));
    put("name", Some(json!(name)));
    put("cover_path", pick("cover_path"));
    put("cover_url", pick("cover_url"));
    put("steam_app_id", if defined("steam_app_id") { Some(js::number(js::to_number(&value["steam_app_id"]))) } else { existing.and_then(|e| e.get("steam_app_id")).cloned() });
    put("shop_url", pick("shop_url").map(|url| js::to_string(&url)).filter(|url| !url.is_empty()).map(Value::from));
    for key in ["wallpaper_path", "wallpaper_url", "steam_wallpaper_path", "steam_wallpaper_url"] { put(key, pick(key)); }
    put("theme_color", normalize_hex_color(pick("theme_color").as_ref()).map(Value::from));
    put("custom_css", Some(json!(pick("custom_css").map(|css| js::to_string(&css)).unwrap_or_default())));
    let filters = value.get("obs_filters").filter(|v| v.is_object()).or_else(|| existing.and_then(|e| e.get("obs_filters")).filter(|v| v.is_object()));
    put("obs_filters", Some(filters.cloned().unwrap_or_else(|| json!({}))));
    for (key, keys) in [("channel_points", &["name", "label"][..]), ("blocked_channel_points", &["name", "label"]), ("macros_on_active", &["name"]), ("macros_on_inactive", &["name"])] {
        let list = if defined(key) { Value::Array(names(&value[key], keys)) } else { existing.and_then(|e| e.get(key)).cloned().unwrap_or_else(|| json!([])) };
        put(key, Some(list));
    }
    let media = match value.get("custom_media").and_then(Value::as_array) {
        Some(items) => Value::Array(items.iter().map(|item| sanitize_media(item, existing.is_none())).collect::<Result<_>>()?),
        None => existing.and_then(|e| e.get("custom_media")).cloned().unwrap_or_else(|| json!([])),
    };
    put("custom_media", Some(media));
    let flag = |key: &str| if defined(key) { js::truthy(&value[key]) } else { existing.is_some_and(|e| js::truthy(&e[key])) };
    put("use_as_media_fallback", Some(json!(flag("use_as_media_fallback"))));
    put("active", Some(json!(flag("active"))));
    put("created_at", Some(existing.and_then(|e| e.get("created_at")).filter(|v| !v.is_null()).cloned().unwrap_or_else(|| json!(now()))));
    put("updated_at", Some(pick("updated_at").map(|at| json!(js::to_string(&at))).unwrap_or_else(|| json!(now()))));
    Ok(Value::Object(entry))
}

fn is_category_file(name: &str) -> bool { name.strip_suffix(".json").is_some_and(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_digit())) }

fn entry_path(root: &Path, id: &str) -> PathBuf { root.join(format!("{id}.json")) }

/// TS `writeCategoryFile`: the normalized entry as `<id>.json`; nothing is written for an entry without id or name.
fn write_entry_in(root: &Path, entry: &Value) -> Result<()> {
    let normalized = normalize_entry(entry, Some(entry))?;
    if normalized["category_id"].as_str().unwrap_or_default().is_empty() || normalized["name"].as_str().unwrap_or_default().is_empty() { return Ok(()); }
    std::fs::create_dir_all(root)?;
    write_atomic(&entry_path(root, normalized["category_id"].as_str().unwrap_or_default()), &format!("{}\n", serde_json::to_string_pretty(&normalized)?))
}

fn write_entry(entry: &Value) {
    if let Err(error) = write_entry_in(&root(), entry) { log::warn(&format!("category library could not write {}: {error:#}", js::to_string(&entry["category_id"]))); }
}

/// Reads the folder: the old single `categories.json` is split into files first; empty files are removed.
fn load_from(root: &Path) -> Categories {
    let mut categories = Categories::new();
    if let Err(error) = std::fs::create_dir_all(root) { log::warn(&format!("category library folder failed: {error}")); return categories; }
    let legacy = root.join("categories.json");
    if let Ok(raw) = std::fs::read_to_string(&legacy) {
        match serde_json::from_str::<Value>(&raw) {
            Ok(parsed) => {
                for (id, raw) in parsed["categories"].as_object().into_iter().flatten() {
                    let mut value = raw.clone();
                    if value.get("category_id").is_none_or(Value::is_null) { value["category_id"] = json!(id); }
                    if let Err(error) = normalize_entry(&value, Some(raw)).and_then(|entry| write_entry_in(root, &entry)) { log::warn(&format!("category library migration skipped invalid category {id}: {error:#}")); }
                }
                let _ = std::fs::remove_file(&legacy);
                log::regular("category library migrated categories.json to per-category files");
            }
            Err(error) => log::warn(&format!("category library migration failed: {error}")),
        }
    }
    let Ok(files) = std::fs::read_dir(root) else { return categories };
    let mut files: Vec<_> = files.flatten().filter(|file| is_category_file(&file.file_name().to_string_lossy())).collect();
    files.sort_by_key(|file| file.file_name());
    for file in files {
        let (name, path) = (file.file_name().to_string_lossy().into_owned(), file.path());
        let result = (|| -> Result<Option<Value>> {
            let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
            // An empty JSON is never valid category data.
            if raw.as_object().is_none_or(Map::is_empty) { let _ = std::fs::remove_file(&path); return Ok(None); }
            let mut value = raw.clone();
            if value.get("category_id").is_none_or(Value::is_null) { value["category_id"] = json!(name.trim_end_matches(".json")); }
            let entry = normalize_entry(&value, Some(&raw))?;
            write_entry_in(root, &entry)?;
            Ok(Some(entry))
        })();
        match result {
            Ok(Some(entry)) => { categories.insert(entry["category_id"].as_str().unwrap_or_default().to_owned(), entry); }
            Ok(None) => {}
            Err(error) => log::warn(&format!("category library ignored invalid file {name}: {error:#}")),
        }
    }
    categories
}

fn load(library: &mut Library) {
    library.loaded = true;
    library.categories = load_from(&root());
    let _ = std::fs::create_dir_all(config_root().join("assets").join("category_library"));
}

/// Writes every entry and removes the files of deleted ones (TS `writeLibrary`).
fn write_library(library: &Library) {
    for entry in library.categories.values() { write_entry(entry); }
    if let Ok(files) = std::fs::read_dir(root()) {
        for file in files.flatten() {
            let name = file.file_name().to_string_lossy().into_owned();
            if is_category_file(&name) && !library.categories.contains_key(name.trim_end_matches(".json")) { let _ = std::fs::remove_file(file.path()); }
        }
    }
    emit_update();
}

// ---- media ----------------------------------------------------------------------------------

fn mime_type(path: &str) -> &'static str {
    match path.rsplit_once('.').map(|(_, extension)| extension.to_ascii_lowercase()).as_deref() {
        Some("png") => "image/png", Some("jpg" | "jpeg") => "image/jpeg", Some("webp") => "image/webp", Some("gif") => "image/gif",
        Some("bmp") => "image/bmp", Some("avif") => "image/avif", Some("svg") => "image/svg+xml", _ => "application/octet-stream",
    }
}

/// TS `encodeImageAsset`: `{base64, data_url}` of an image in the media folder.
fn encode_image(path: &str) -> Option<Value> {
    use base64::Engine;
    if path.is_empty() || assets::is_video(path) || !assets::is_image(path) { return None; }
    let resolved = assets::resolve(path).ok()?;
    let meta = std::fs::metadata(&resolved).ok().filter(|meta| meta.is_file())?;
    let (modified, size) = (meta.modified().ok()?, meta.len());
    let mut cache = ENCODED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, length, value)) = cache.get(&resolved) && *at == modified && *length == size { return Some(value.clone()); }
    let bytes = match std::fs::read(&resolved) { Ok(bytes) => bytes, Err(error) => { log::warn(&format!("category library image encode failed for {path}: {error}")); return None; } };
    let base64 = base64::engine::general_purpose::STANDARD.encode(bytes);
    let value = json!({"base64": base64, "data_url": format!("data:{};base64,{base64}", mime_type(path))});
    cache.insert(resolved, (modified, size, value.clone()));
    Some(value)
}

fn slot_media(media: &Value, settings: &Value) -> Option<Value> {
    let slot = media_slots(settings).into_iter().find(|slot| slot["name"] == media["name"])?;
    let mut result = media.as_object().cloned().unwrap_or_default();
    for key in ["target", "orientation"] { if let Some(value) = slot.get(key) { result.insert(key.into(), value.clone()); } }
    result.insert("type".into(), json!(if assets::is_video(media["path"].as_str().unwrap_or_default()) { "video" } else { "image" }));
    for key in ["autoplay", "loop", "muted"] { if let Some(value) = slot.get(key) { result.insert(key.into(), value.clone()); } }
    Some(Value::Object(result))
}

fn custom_media(entry: &Value, settings: &Value) -> Vec<Value> {
    entry["custom_media"].as_array().into_iter().flatten().filter_map(|media| slot_media(media, settings)).collect()
}

fn with_source(media: Value, source: &Value, active: &Value) -> Value {
    let mut media = media.as_object().cloned().unwrap_or_default();
    media.insert("source_category_id".into(), source["category_id"].clone());
    media.insert("source_category_name".into(), source["name"].clone());
    media.insert("fallback".into(), json!(source["category_id"] != active["category_id"]));
    Value::Object(media)
}

fn text_of<'a>(entry: &'a Value, key: &str) -> Option<&'a str> { entry.get(key).and_then(Value::as_str).filter(|text| !text.is_empty()) }

fn fixed_media(name: &str, path: &str, orientation: &str) -> Value {
    json!({"name": name, "path": path, "target": name, "orientation": orientation, "type": if assets::is_video(path) { "video" } else { "image" }, "autoplay": true, "loop": true, "muted": true})
}

/// TS `findMediaSource`: cover, background and the slots, each from the category or else from the fallback category.
fn find_media_source(categories: &Categories, settings: &Value, entry: &Value) -> Option<Value> {
    let fallback = categories.values().find(|item| js::truthy(&item["use_as_media_fallback"]) && item["category_id"] != entry["category_id"]);
    let mut media = Vec::new();
    let own = text_of(entry, "cover_path");
    if let Some((path, source)) = own.map(|path| (path, entry)).or_else(|| fallback.and_then(|f| text_of(f, "cover_path").map(|path| (path, f)))) {
        media.push(with_source(fixed_media("cover", path, "vertical"), source, entry));
    }
    let wallpaper = |item: &'_ Value| text_of(item, "wallpaper_path").or_else(|| text_of(item, "steam_wallpaper_path")).map(str::to_owned);
    if let Some((path, source)) = wallpaper(entry).map(|path| (path, entry)).or_else(|| fallback.and_then(|f| wallpaper(f).map(|path| (path, f)))) {
        media.push(with_source(fixed_media("background", &path, "horizontal"), source, entry));
    }
    let own_by_name: Vec<Value> = custom_media(entry, settings);
    let fallback_by_name: Vec<Value> = fallback.map(|f| custom_media(f, settings)).unwrap_or_default();
    for slot in media_slots(settings) {
        let find = |list: &Vec<Value>| list.iter().rev().find(|media| media["name"] == slot["name"]).cloned();
        if let Some(selected) = find(&own_by_name) { media.push(with_source(selected, entry, entry)); }
        else if let (Some(selected), Some(source)) = (find(&fallback_by_name), fallback) { media.push(with_source(selected, source, entry)); }
    }
    (!media.is_empty()).then(|| json!({"entry": entry, "media": media}))
}

/// TS `getActiveCategoryTemplateMedia`: every slot, empty ones included, with the images inlined.
fn template_media(categories: &Categories, settings: &Value, entry: Option<&Value>) -> Value {
    let source = entry.and_then(|entry| find_media_source(categories, settings, entry));
    let mut by_name: HashMap<String, Value> = HashMap::new();
    for media in source.as_ref().and_then(|source| source["media"].as_array()).into_iter().flatten() {
        let mut media = media.as_object().cloned().unwrap_or_default();
        let encoded = if media.get("type").and_then(Value::as_str) == Some("video") { None } else { encode_image(media.get("path").and_then(Value::as_str).unwrap_or_default()) };
        media.insert("base64".into(), encoded.as_ref().map_or(json!(""), |e| e["base64"].clone()));
        media.insert("data_url".into(), encoded.as_ref().map_or(json!(""), |e| e["data_url"].clone()));
        by_name.insert(media.get("name").map(js::to_string).unwrap_or_default(), Value::Object(media));
    }
    let empty = |name: &str, target: &str, orientation: &Value| json!({"name": name, "path": "", "target": target, "orientation": orientation, "type": "image", "autoplay": true, "loop": true, "muted": true,
        "source_category_id": null, "source_category_name": null, "fallback": false, "base64": "", "data_url": ""});
    let mut result = Map::new();
    result.insert("cover".into(), by_name.get("cover").cloned().unwrap_or_else(|| empty("cover", "cover", &json!("vertical"))));
    result.insert("background".into(), by_name.get("background").cloned().unwrap_or_else(|| empty("background", "background", &json!("horizontal"))));
    for slot in media_slots(settings) {
        let name = js::to_string(&slot["name"]);
        let target = [&slot["target"], &slot["orientation"], &slot["name"]].into_iter().find(|v| js::truthy(v)).map_or("default".to_owned(), js::to_string);
        result.insert(name.clone(), by_name.get(&name).cloned().unwrap_or_else(|| empty(&name, &target, &slot["orientation"])));
    }
    Value::Object(result)
}

fn media_target(media: &Value) -> String {
    format!("category-{}", [&media["target"], &media["orientation"]].into_iter().find(|v| js::truthy(v)).map_or("default".to_owned(), js::to_string))
}

/// The `show_media` notifications of the effective media.
fn media_notifications(entry: &Value, source: &Value) -> Vec<Value> {
    source["media"].as_array().into_iter().flatten().map(|media| json!({
        "media": "show_media", "target": media_target(media), "name": media["name"], "path": media["path"], "type": media["type"],
        "autoplay": media["autoplay"], "loop": media["loop"], "muted": media["muted"], "orientation": media["orientation"],
        "category_id": entry["category_id"],
        "media_category_id": if media["source_category_id"].is_null() { source["entry"]["category_id"].clone() } else { media["source_category_id"].clone() },
        "media_category_name": if media["source_category_name"].is_null() { source["entry"]["name"].clone() } else { media["source_category_name"].clone() },
        "fallback": media["fallback"] == json!(true),
    })).collect()
}

/// TS `getActiveCategoryMediaReplayNotifications`: clear every category target, then show the current media.
fn media_replay() -> Vec<Value> {
    let settings = library_settings();
    let (entry, categories) = { let library = library(); (active_in(&library), library.categories.clone()) };
    let shown = entry.as_ref().filter(|_| js::truthy(&settings["enabled"]) && js::truthy(&settings["apply_media"]))
        .and_then(|entry| find_media_source(&categories, &settings, entry).map(|source| media_notifications(entry, &source))).unwrap_or_default();
    let mut targets: BTreeSet<String> = ["category-background".to_owned(), "category-cover".to_owned()].into();
    for slot in media_slots(&settings) {
        targets.insert(format!("category-{}", [&slot["target"], &slot["orientation"], &slot["name"]].into_iter().find(|v| js::truthy(v)).map_or("default".to_owned(), js::to_string)));
    }
    targets.extend(shown.iter().filter_map(|media| media["target"].as_str().map(str::to_owned)));
    let clears = targets.into_iter().map(|target| json!({"media": "clear_media", "target": target}));
    if js::truthy(&settings["enabled"]) && js::truthy(&settings["apply_media"]) { clears.chain(shown).collect() } else { clears.collect() }
}

// ---- active category and payloads -----------------------------------------------------------

fn active_in(library: &Library) -> Option<Value> {
    library.categories.get(&library.active).cloned().or_else(|| library.categories.values().find(|entry| js::truthy(&entry["active"])).cloned())
}

/// TS `getActiveCategoryEntry`.
pub fn active_entry() -> Option<Value> {
    let mut library = library();
    let active = active_in(&library)?;
    library.active = active["category_id"].as_str().unwrap_or_default().to_owned();
    Some(active)
}

/// TS `setActiveCategoryObsFilters`: replaces the OBS filters of the active category.
pub fn set_active_obs_filters(filters: &Value) -> Result<Value> {
    let mut library = library();
    let id = active_in(&library).map(|entry| entry["category_id"].as_str().unwrap_or_default().to_owned()).ok_or_else(|| anyhow!("no active category"))?;
    let entry = library.categories.get_mut(&id).ok_or_else(|| anyhow!("no active category"))?;
    entry["obs_filters"] = if filters.is_object() { filters.clone() } else { json!({}) };
    entry["updated_at"] = json!(now());
    let saved = entry["obs_filters"].clone();
    write_library(&library);
    Ok(saved)
}

/// TS `getCategoryEntry`.
pub fn entry(id: &str) -> Option<Value> { library().categories.get(id).cloned() }

fn has_filters(entry: &Value) -> bool { entry["obs_filters"].as_object().is_some_and(|filters| !filters.is_empty()) }

/// TS `findObsFilterSource`: the entry's own filters, else those of the fallback category.
fn filter_source(categories: &Categories, entry: Option<&Value>) -> Option<Value> {
    let entry = entry?;
    if has_filters(entry) { return Some(entry.clone()); }
    categories.values().find(|item| js::truthy(&item["use_as_media_fallback"]) && has_filters(item)).cloned()
}

/// The active category and the entry its OBS filters come from (TS `getActiveCategoryEntry` + `findObsFilterSource`).
pub fn active_filter_source() -> Option<(Value, Option<Value>)> {
    let active = active_entry()?;
    let source = filter_source(&library().categories, Some(&active));
    Some((active, source))
}

fn filter_payload(categories: &Categories, active: Option<&Value>) -> Value {
    let source = filter_source(categories, active);
    json!({
        "category_id": active.map_or(Value::Null, |entry| entry["category_id"].clone()),
        "obs_filter_category_id": source.as_ref().map_or(Value::Null, |entry| entry["category_id"].clone()),
        "obs_filter_category_name": source.as_ref().map_or(Value::Null, |entry| entry["name"].clone()),
        "fallback": matches!((active, &source), (Some(active), Some(source)) if active["category_id"] != source["category_id"]),
        "filters": source.map_or_else(|| json!({}), |entry| entry["obs_filters"].clone()),
    })
}

fn channel_point_state(active: Option<&Value>) -> Value {
    json!({
        "category_id": active.map_or(Value::Null, |entry| entry["category_id"].clone()),
        "category_name": active.map_or(Value::Null, |entry| entry["name"].clone()),
        "channel_points": active.map_or_else(|| json!([]), |entry| entry["channel_points"].clone()),
        "blocked_channel_points": active.map_or_else(|| json!([]), |entry| entry["blocked_channel_points"].clone()),
    })
}

fn style_payload(settings: &Value, active: Option<&Value>) -> Value {
    let applied = js::truthy(&settings["enabled"]) && js::truthy(&settings["apply_custom_css"]);
    json!({
        "category_id": active.map_or(Value::Null, |entry| entry["category_id"].clone()),
        "category_name": active.map_or(Value::Null, |entry| entry["name"].clone()),
        "css": if applied { active.and_then(|entry| entry.get("custom_css")).cloned().unwrap_or_else(|| json!("")) } else { json!("") },
    })
}

fn active_payload(categories: &Categories, settings: &Value, active: Option<&Value>) -> Value {
    json!({
        "category": active.cloned().unwrap_or(Value::Null),
        "effective_media": active.and_then(|entry| find_media_source(categories, settings, entry)).unwrap_or(Value::Null),
        "effective_obs_filters": filter_payload(categories, active),
        "active_channel_points": channel_point_state(active),
    })
}

fn sorted(categories: &Categories) -> Vec<Value> {
    let mut list: Vec<Value> = categories.values().cloned().collect();
    list.sort_by_key(|entry| (js::to_string(&entry["name"]).to_lowercase(), js::to_string(&entry["name"])));
    list
}

/// TS `getCategoryLibrary`: what the category browser shows.
pub async fn library_payload() -> Value {
    let steam = crate::config::integrations::section("steam").await;
    let settings = library_settings();
    let (categories, active) = { let library = library(); (library.categories.clone(), active_in(&library)) };
    let media = template_media(&categories, &settings, active.as_ref());
    let active_category = active.as_ref().map(|entry| { let mut entry = entry.clone(); entry["media"] = media; entry });
    json!({
        "version": 1,
        "enabled": settings["enabled"],
        "settings": settings,
        "steam": {"configured": steam["api_key"].as_str().is_some_and(|key| !key.trim().is_empty())},
        "active_category_id": active.as_ref().map_or(Value::Null, |entry| entry["category_id"].clone()),
        "active_category": active_category.unwrap_or(Value::Null),
        "effective_media": active.as_ref().and_then(|entry| find_media_source(&categories, &settings, entry)).unwrap_or(Value::Null),
        "effective_obs_filters": filter_payload(&categories, active.as_ref()),
        "active_channel_points": channel_point_state(active.as_ref()),
        "active_style": {
            "category_id": active.as_ref().map_or(Value::Null, |entry| entry["category_id"].clone()),
            "category_name": active.as_ref().map_or(Value::Null, |entry| entry["name"].clone()),
            "css": style_payload(&settings, active.as_ref())["css"],
        },
        "categories": sorted(&categories),
    })
}

/// Publishes the library, the active category and its style (TS `emitCategoryLibraryUpdate`; the
/// other two are `initialSend`s of TS).
async fn publish() {
    let settings = library_settings();
    let (categories, active) = { let library = library(); (library.categories.clone(), active_in(&library)) };
    let payload = library_payload().await;
    log::regular(&format!("category library notify: {} categories, active={}", payload["categories"].as_array().map_or(0, Vec::len), active.as_ref().map_or("none".to_owned(), |entry| js::to_string(&entry["category_id"]))));
    registry::notify("notify_category_library_update", payload);
    registry::notify("notify_category_active", active_payload(&categories, &settings, active.as_ref()));
    registry::notify("notify_category_style_update", style_payload(&settings, active.as_ref()));
}

/// TS `emitCategoryLibraryUpdate`.
pub fn emit_update() { runtime::spawn(publish()); }

fn emit_style(entry: Option<&Value>) {
    registry::notify("notify_category_style_update", json!({
        "category_id": entry.map_or(Value::Null, |entry| entry["category_id"].clone()),
        "category_name": entry.map_or(Value::Null, |entry| entry["name"].clone()),
        "css": entry.and_then(|entry| entry.get("custom_css")).cloned().unwrap_or_else(|| json!("")),
    }));
}

// ---- changes --------------------------------------------------------------------------------

/// TS `saveCategoryEntry`.
pub fn save_entry(input: &Value) -> Result<Value> {
    let source = if input.get("category").is_some_and(js::truthy) { &input["category"] } else { input };
    let id = safe_id(source.get("category_id").filter(|v| !v.is_null()).or_else(|| source.get("categoryId")))?;
    let (saved, active) = {
        let mut library = library();
        let mut saved = normalize_entry(source, library.categories.get(&id))?;
        if let Some(items) = source.get("custom_media").and_then(Value::as_array) {
            saved["custom_media"] = Value::Array(items.iter().map(|item| sanitize_media(item, true)).collect::<Result<_>>()?);
        }
        library.categories.insert(id.clone(), saved.clone());
        // Only one category can be the global media fallback.
        if js::truthy(&saved["use_as_media_fallback"]) {
            for (other, entry) in library.categories.iter_mut() { if *other != id { entry["use_as_media_fallback"] = json!(false); } }
        }
        write_library(&library);
        (saved, library.active == id)
    };
    if active { let applied = saved.clone(); runtime::spawn(async move { apply_active(&applied).await }); }
    Ok(saved)
}

/// TS `deleteCategoryEntry`.
pub fn delete_entry(id: &Value) -> Result<Value> {
    let id = safe_id(Some(id))?;
    let mut library = library();
    let was_active = library.active == id || library.categories.get(&id).is_some_and(|entry| js::truthy(&entry["active"]));
    library.categories.remove(&id);
    if was_active {
        library.active.clear();
        clear_active_media(&mut library);
        emit_style(None);
    }
    write_library(&library);
    Ok(json!({"category_id": id}))
}

fn clear_active_media(library: &mut Library) {
    for target in std::mem::take(&mut library.media_targets) { registry::notify("notify_media_update", json!({"media": "clear_media", "target": target})); }
}

fn mark_active(id: &str) -> Result<Value> {
    let mut library = library();
    if !library.categories.contains_key(id) { bail!("category not found"); }
    let mut changed = Vec::new();
    for category in library.categories.values_mut() {
        let should_be = category["category_id"].as_str() == Some(id);
        if js::truthy(&category["active"]) != should_be {
            category["active"] = json!(should_be);
            category["updated_at"] = json!(now());
            changed.push(category.clone());
        }
    }
    for category in &changed { write_entry(category); }
    library.active = id.to_owned();
    Ok(library.categories[id].clone())
}

async fn run_macros(entry: &Value, phase: &str, previous: Option<&Value>, next: Option<&Value>) {
    let list = if phase == "active" { &entry["macros_on_active"] } else { &entry["macros_on_inactive"] };
    let Some(list) = list.as_array().filter(|list| !list.is_empty()) else { return };
    let variables: Map<String, Value> = [
        ("category", entry.clone()), ("category_phase", json!(phase)), ("category_id", entry["category_id"].clone()), ("category_name", entry["name"].clone()),
        ("previous_category", previous.cloned().unwrap_or(Value::Null)), ("next_category", next.cloned().unwrap_or(Value::Null)),
    ].into_iter().map(|(key, value)| (key.to_owned(), value)).collect();
    for name in list.iter().map(|name| js::to_string(name).trim().to_owned()).filter(|name| !name.is_empty()) {
        log::regular(&format!("category library trigger {phase} macro: {name} ({}/{})", js::to_string(&entry["name"]), js::to_string(&entry["category_id"])));
        if !macros::trigger(&name, variables.clone()).await { log::warn(&format!("category library {phase} macro failed {name}: macro not found")); }
    }
}

/// TS `runCategoryTransitionMacros`: the old category's inactive macros, then the new one's active macros.
async fn run_transition(previous: Option<&Value>, next: Option<&Value>) {
    if previous.map(|entry| &entry["category_id"]) == next.map(|entry| &entry["category_id"]) { return; }
    if let Some(previous) = previous { run_macros(previous, "inactive", Some(previous), next).await; }
    if let Some(next) = next { run_macros(next, "active", previous, Some(next)).await; }
}

/// TS `applyActiveCategory`: theme color, custom CSS, overlay media, OBS filters and channel points.
async fn apply_active(entry: &Value) {
    let settings = library_settings();
    if !js::truthy(&settings["enabled"]) { return; }
    let color = entry["theme_color"].as_str().filter(|color| !color.is_empty() && js::truthy(&settings["apply_theme_color"]));
    theme::set_manual_color(color);
    // The overlay theme and the template variables are rebuilt from the same category state.
    theme::fetch().await;
    theme::push();
    log::regular(&format!("category library theme applied: {} ({}) color={}", js::to_string(&entry["name"]), js::to_string(&entry["category_id"]), color.map_or("default".to_owned(), |color| format!("#{color}"))));
    emit_style(js::truthy(&settings["apply_custom_css"]).then_some(entry));

    let categories = library().categories.clone();
    let source = find_media_source(&categories, &settings, entry);
    if js::truthy(&settings["apply_media"]) {
        clear_active_media(&mut library());
        for media in source.as_ref().map(|source| media_notifications(entry, source)).unwrap_or_default() {
            library().media_targets.insert(js::to_string(&media["target"]));
            registry::notify("notify_media_update", media);
        }
    }
    if js::truthy(&settings["apply_obs_filters"]) {
        crate::sources::update().await;
    }
    if js::truthy(&settings["apply_channel_points"])
        && let Err(error) = channel_points::update().await { log::warn(&format!("category library channel point apply failed for {}: {error:#}", js::to_string(&entry["name"]))); }
    publish().await;
}

/// TS `activateCategory`.
pub async fn activate(id: &Value) -> Result<Value> {
    let id = safe_id(Some(id))?;
    let previous = active_entry();
    let entry = mark_active(&id)?;
    publish().await;
    run_transition(previous.as_ref(), Some(&entry)).await;
    apply_active(&entry).await;
    Ok(entry)
}

fn update_entry(id: &str, change: impl FnOnce(&mut Value)) -> Option<Value> {
    let mut library = library();
    let entry = library.categories.get_mut(id)?;
    change(entry);
    Some(entry.clone())
}

fn store_entry(entry: &Value) { if let Some(id) = entry["category_id"].as_str() { library().categories.insert(id.to_owned(), entry.clone()); } }

/// TS `syncTwitchCategory`: the channel changed its category; create, activate and enrich the entry.
pub async fn sync_twitch_category(client: &TwitchClient, event: &Value) -> Option<Value> {
    let settings = library_settings();
    let name = event.get("categoryName").filter(|v| !v.is_null()).map_or("unknown".to_owned(), js::to_string);
    let raw_id = event.get("categoryId").filter(|v| js::truthy(v));
    log::regular(&format!("category library sync: enabled={} category={name} ({})", js::truthy(&settings["enabled"]), raw_id.map_or("none".to_owned(), js::to_string)));
    if !js::truthy(&settings["enabled"]) { log::notice("category library sync skipped: disabled in streambot-settings.json"); return None; }
    let Some(raw_id) = raw_id else { log::warn("category library sync skipped: Twitch category id is missing"); return None };
    let id = match safe_id(Some(raw_id)) { Ok(id) => id, Err(error) => { log::warn(&format!("category library sync failed: {error}")); return None; } };
    let previous = active_entry();
    let existing = entry(&id);
    if existing.is_none() && !js::truthy(&settings["auto_create"]) { return None; }

    let game = match client.game_by_id(&id).await { Ok(game) => game, Err(error) => { log::warn(&format!("category library Twitch lookup failed: {error:#}")); None } };
    match existing {
        None => {
            let game_name = game.as_ref().and_then(|game| game["name"].as_str());
            let name = event.get("categoryName").filter(|v| js::truthy(v)).map(js::to_string).or(game_name.map(str::to_owned)).unwrap_or_else(|| format!("Category {id}"));
            match normalize_entry(&json!({"category_id": id, "name": name, "custom_media": [], "channel_points": [], "blocked_channel_points": [], "macros_on_active": [], "macros_on_inactive": [], "use_as_media_fallback": false}), None) {
                Ok(created) => { store_entry(&created); log::regular(&format!("category library created {name} ({id})")); }
                Err(error) => { log::warn(&format!("category library could not create {id}: {error:#}")); return None; }
            }
        }
        Some(existing) => if let Some(new_name) = event.get("categoryName").and_then(Value::as_str).filter(|name| !name.is_empty() && existing["name"].as_str() != Some(*name)) {
            update_entry(&id, |entry| { entry["name"] = json!(new_name); entry["updated_at"] = json!(now()); });
        },
    }
    // Active before any download, so the theme, channel point and OBS helpers already see it.
    let Ok(activated) = mark_active(&id) else { return None };
    write_entry(&activated);
    log::regular(&format!("category library active: {} ({id})", js::to_string(&activated["name"])));
    publish().await;
    run_transition(previous.as_ref(), Some(&activated)).await;

    let mut entry = activated;
    remote::ensure_cover(&mut entry, game.as_ref()).await;
    remote::ensure_steam_wallpaper(&mut entry).await;
    remote::ensure_theme_color(&mut entry).await;
    entry["updated_at"] = json!(now());
    store_entry(&entry);
    write_entry(&entry);
    assets::emit_update().await;
    apply_active(&entry).await;
    log::regular(&format!("category library applied: {} ({id})", js::to_string(&entry["name"])));
    Some(entry)
}

/// TS `refreshCategory`: downloads the generated fields again.
pub async fn refresh(id: &Value, client: Option<&TwitchClient>) -> Result<Value> {
    let id = safe_id(Some(id))?;
    let Some(mut entry) = entry(&id) else { bail!("category not found") };
    let game = match client { Some(client) => client.game_by_id(entry["category_id"].as_str().unwrap_or_default()).await.ok().flatten(), None => None };
    // Clearing the generated fields makes the refresh fetch them again.
    if let Some(map) = entry.as_object_mut() {
        for key in ["cover_path", "cover_url", "steam_wallpaper_path", "steam_wallpaper_url"] { map.shift_remove(key); }
        if js::truthy(&library_settings()["auto_theme_color"]) { map.shift_remove("theme_color"); }
    }
    remote::ensure_cover(&mut entry, game.as_ref()).await;
    remote::ensure_steam_wallpaper(&mut entry).await;
    remote::ensure_theme_color(&mut entry).await;
    entry["updated_at"] = json!(now());
    store_entry(&entry);
    write_library(&library());
    assets::emit_update().await;
    if library().active == id { apply_active(&entry).await; }
    Ok(entry)
}

/// TS `initCategoryLibrary`: publishes the library and, when enabled, syncs the channel's current category.
pub async fn init(client: Option<&TwitchClient>) {
    let settings = library_settings();
    let Some(client) = client.filter(|_| js::truthy(&settings["enabled"])) else { publish().await; return };
    let Some(channel) = client.primary_channel_id().map(str::to_owned) else {
        log::notice("category library initial sync skipped: primary channel is not loaded");
        publish().await;
        return;
    };
    let info = client.helix(reqwest::Method::GET, "channels", &[("broadcaster_id", channel.as_str())], None).await.ok()
        .and_then(|info| info["data"].as_array().and_then(|list| list.first()).cloned());
    let Some(info) = info.filter(|info| !info["game_id"].as_str().unwrap_or_default().is_empty()) else {
        log::notice("category library initial sync skipped: channel has no category");
        publish().await;
        return;
    };
    let (game_id, game_name) = (js::to_string(&info["game_id"]), js::to_string(&info["game_name"]));
    match entry(&game_id) {
        Some(existing) => log::regular(&format!("category library startup: found {} ({game_id})", js::to_string(&existing["name"]))),
        None if js::truthy(&settings["auto_create"]) => log::regular(&format!("category library startup: {game_name} is missing, creating it")),
        None => log::regular(&format!("category library startup: {game_name} is missing and auto-create is disabled")),
    }
    sync_twitch_category(client, &json!({"categoryId": game_id, "categoryName": game_name})).await;
    publish().await;
}

/// TS `getResolvedActiveCategoryTemplateEntry`: the active entry with the effective wallpaper, media and selectors.
fn resolved_active(categories: &Categories, settings: &Value, active: Option<&Value>) -> Value {
    let Some(entry) = active else { return Value::Null };
    let media = template_media(categories, settings, Some(entry));
    let background = &media["background"];
    let mut resolved = entry.clone();
    let is_image = background["type"] == "image";
    resolved["wallpaper_path"] = [&background["path"], &entry["wallpaper_path"], &entry["steam_wallpaper_path"]].into_iter().find(|v| js::truthy(v)).cloned().unwrap_or_else(|| json!(""));
    resolved["wallpaper_base64"] = if is_image { background.get("base64").cloned().unwrap_or_else(|| json!("")) } else { json!("") };
    resolved["wallpaper_data_url"] = if is_image { background.get("data_url").cloned().unwrap_or_else(|| json!("")) } else { json!("") };
    resolved["media"] = media;
    resolved["effective_obs_filters"] = filter_payload(categories, Some(entry));
    resolved["active_channel_points"] = channel_point_state(Some(entry));
    resolved
}

/// The `category` and `category_library` roots of the template context.
fn template_context() -> (Value, Value) {
    let settings = library_settings();
    let (categories, active) = { let library = library(); (library.categories.clone(), active_in(&library)) };
    let resolved = resolved_active(&categories, &settings, active.as_ref());
    let fallback = categories.values().find(|item| js::truthy(&item["use_as_media_fallback"]));
    let library_context = json!({
        "enabled": settings["enabled"],
        "active_category_id": resolved["category_id"],
        "active_category": resolved,
        "active": resolved,
        "media": if resolved.is_null() { template_media(&categories, &settings, None) } else { resolved["media"].clone() },
        "fallback_category_id": fallback.map_or(Value::Null, |item| item["category_id"].clone()),
        "fallback_category_name": fallback.map_or(Value::Null, |item| item["name"].clone()),
    });
    (library_context, resolved)
}

/// Registers what a fresh client gets replayed and the template roots.
pub fn register_replay() {
    registry::register_replay("notify_media_update", media_replay);
    macros::context::register("category_library", |_| template_context().0);
    macros::context::register("category", |_| template_context().1);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Value { settings::defaults()["category_library"].clone() }

    fn entry(id: &str, extra: Value) -> Value {
        let mut base = json!({"category_id": id, "name": format!("Game {id}")});
        for (key, value) in extra.as_object().unwrap().iter().filter(|(key, _)| *key != "custom_media") { base[key] = value.clone(); }
        let mut entry = normalize_entry(&base, None).unwrap();
        // Set directly: the media files do not exist in a test.
        if let Some(media) = extra.get("custom_media") { entry["custom_media"] = media.clone(); }
        entry
    }

    #[test]
    fn entries_are_normalized_like_ts() {
        let created = normalize_entry(&json!({"categoryId": 12, "theme_color": "#ABCDEF", "channel_points": ["A", "a", {"label": " B "}, ""], "steam_app_id": "7", "unknown": 1}), None).unwrap();
        assert_eq!(created["category_id"], "12");
        assert_eq!(created["name"], "Category 12");
        assert_eq!(created["theme_color"], "abcdef");
        assert_eq!(created["channel_points"], json!(["A", "B"]));
        assert_eq!(created["steam_app_id"], 7);
        assert!(created.get("unknown").is_none() && created.get("cover_path").is_none());
        assert_eq!(created["active"], false);
        assert!(created["created_at"].as_str().is_some_and(|at| at.ends_with('Z')));
        // `existing` fills what the value leaves out.
        let updated = normalize_entry(&json!({"name": "New"}), Some(&created)).unwrap();
        assert_eq!((updated["name"].clone(), updated["theme_color"].clone(), updated["created_at"].clone()), (json!("New"), json!("abcdef"), created["created_at"].clone()));
        assert!(normalize_entry(&json!({"category_id": "abc"}), None).is_err());
        assert_eq!(normalize_entry(&json!({"category_id": "1", "theme_color": "zzz"}), None).unwrap().get("theme_color"), None);
    }

    #[test]
    fn media_comes_from_the_category_or_the_fallback() {
        let mut categories = Categories::new();
        let active = entry("1", json!({"cover_path": "c/own.png", "custom_media": [{"name": "horizontal", "path": "c/h.webm"}]}));
        let fallback = entry("2", json!({"use_as_media_fallback": true, "cover_path": "c/fb.png", "wallpaper_path": "c/wall.webm", "custom_media": [{"name": "vertical", "path": "c/v.mp4"}]}));
        categories.insert("1".into(), active.clone());
        categories.insert("2".into(), fallback);
        let source = find_media_source(&categories, &settings(), &active).unwrap();
        let media = source["media"].as_array().unwrap();
        let summary: Vec<(String, String, bool, String)> = media.iter().map(|m| (js::to_string(&m["name"]), js::to_string(&m["path"]), m["fallback"] == true, js::to_string(&m["type"]))).collect();
        assert_eq!(summary, vec![
            ("cover".into(), "c/own.png".into(), false, "image".into()),
            ("background".into(), "c/wall.webm".into(), true, "video".into()),
            ("horizontal".into(), "c/h.webm".into(), false, "video".into()),
            ("vertical".into(), "c/v.mp4".into(), true, "video".into()),
        ]);
        assert_eq!(media[3]["source_category_id"], "2");
        assert_eq!(media_target(&media[2]), "category-horizontal");
        let notifications = media_notifications(&active, &source);
        assert_eq!((notifications[1]["media_category_id"].clone(), notifications[1]["fallback"].clone()), (json!("2"), json!(true)));
        // Template media lists every slot, filled or not.
        let template = template_media(&categories, &settings(), None);
        assert_eq!(template.as_object().unwrap().keys().collect::<Vec<_>>(), ["cover", "background", "horizontal", "vertical"]);
        assert_eq!(template["cover"]["path"], "");
    }

    #[test]
    fn obs_filters_fall_back_and_payloads_are_shaped() {
        let mut categories = Categories::new();
        let plain = entry("1", json!({}));
        let filters = entry("2", json!({"use_as_media_fallback": true, "obs_filters": {"uuid": {"name": "x"}}}));
        categories.insert("1".into(), plain.clone());
        categories.insert("2".into(), filters);
        let payload = filter_payload(&categories, Some(&plain));
        assert_eq!((payload["fallback"].clone(), payload["obs_filter_category_id"].clone()), (json!(true), json!("2")));
        assert_eq!(filter_payload(&categories, None)["filters"], json!({}));
        let style = style_payload(&settings(), Some(&entry("1", json!({"custom_css": "a{}"}))));
        assert_eq!(style["css"], "", "disabled library applies no css");
        let mut enabled = settings();
        enabled["enabled"] = json!(true);
        assert_eq!(style_payload(&enabled, Some(&entry("1", json!({"custom_css": "a{}"}))))["css"], "a{}");
        assert_eq!(sorted(&categories).iter().map(|e| js::to_string(&e["name"])).collect::<Vec<_>>(), ["Game 1", "Game 2"]);
    }

    #[test]
    fn files_load_and_repair() {
        let dir = std::env::temp_dir().join(format!("category-library-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("5.json"), r#"{"name": "Five", "theme_color": "FFAA00"}"#).unwrap();
        std::fs::write(dir.join("6.json"), "{}").unwrap();
        std::fs::write(dir.join("7.json"), "nope").unwrap();
        std::fs::write(dir.join("notes.json"), "{}").unwrap();
        std::fs::write(dir.join("categories.json"), r#"{"categories": {"9": {"name": "Nine"}}}"#).unwrap();
        let categories = load_from(&dir);
        assert_eq!(categories.keys().collect::<Vec<_>>(), ["5", "9"]);
        assert_eq!(categories["5"]["theme_color"], "ffaa00");
        assert!(!dir.join("6.json").exists() && !dir.join("categories.json").exists() && dir.join("9.json").exists());
        let repaired: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("5.json")).unwrap()).unwrap();
        assert_eq!(repaired["category_id"], "5");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
