//! What the category library downloads: the Twitch cover, the Steam wallpaper, the theme color
//! from the cover (ffmpeg) and the import from the website.
use super::*;
use crate::{config, overlay::assets::resolve};
use std::{fmt, time::{Duration, Instant}};

const USER_AGENT: &str = "stream-overlord/1.0";

static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| reqwest::Client::builder().user_agent(USER_AGENT).build().expect("http client"));
static STEAM_APPS: LazyLock<Mutex<Option<(Instant, Vec<(u64, String)>)>>> = LazyLock::new(Default::default);

/// TS `RemoteAssetHttpError`.
#[derive(Debug)]
struct HttpStatus(u16);
impl fmt::Display for HttpStatus { fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "download failed ({})", self.0) } }
impl std::error::Error for HttpStatus {}

/// JS `!entry[key]`.
fn unset(entry: &Value, key: &str) -> bool { !js::truthy(&entry[key]) }

fn text(value: &Value) -> String { if value.is_null() { String::new() } else { js::to_string(value).trim().to_owned() } }

/// TS `downloadToAsset`: saves `url` below the media folder and returns the relative path.
async fn download_to_asset(url: &str, relative: &str) -> Result<String> {
    let response = HTTP.get(url).send().await?;
    if !response.status().is_success() { return Err(HttpStatus(response.status().as_u16()).into()); }
    let bytes = response.bytes().await?;
    let target = resolve(relative)?;
    if let Some(parent) = target.parent() { tokio::fs::create_dir_all(parent).await?; }
    tokio::fs::write(&target, &bytes).await?;
    Ok(relative.replace('\\', "/"))
}

fn exists(path: Option<&str>) -> bool { path.filter(|path| !path.is_empty()).and_then(|path| resolve(path).ok()).is_some_and(|path| path.exists()) }

/// TS `ensureCover`: the Twitch box art as `cover.jpg`.
pub(super) async fn ensure_cover(entry: &mut Value, game: Option<&Value>) {
    let settings = library_settings();
    if !js::truthy(&settings["fetch_cover"]) || exists(entry["cover_path"].as_str()) { return; }
    let source = game.and_then(|game| game["box_art_url"].as_str()).map(|url| url.replace("{width}", "600").replace("{height}", "800")).unwrap_or_default();
    if source.is_empty() { return; }
    let relative = format!("category_library/{}/cover.jpg", js::to_string(&entry["category_id"]));
    match download_to_asset(&source, &relative).await {
        Ok(path) => { entry["cover_path"] = json!(path); entry["cover_url"] = json!(source); }
        Err(error) => log::warn(&format!("category library cover download failed: {error:#}")),
    }
}

fn normalize_steam_name(name: &str) -> String {
    let cleaned: String = name.to_lowercase().chars().map(|c| if "™®©:–—-".contains(c) { ' ' } else { c }).map(|c| if c.is_ascii_alphanumeric() { c } else { ' ' }).collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The Steam app list (IStoreService, paginated), cached for six hours.
async fn steam_apps(key: &str) -> Result<Vec<(u64, String)>> {
    if let Some((expires, apps)) = STEAM_APPS.lock().unwrap_or_else(|e| e.into_inner()).as_ref() { if *expires > Instant::now() { return Ok(apps.clone()); } }
    let mut apps = Vec::new();
    let mut last = 0u64;
    for _ in 0..20 {
        let mut query = vec![("key", key.to_owned()), ("include_games", "true".into()), ("include_dlc", "false".into()), ("include_software", "false".into()),
            ("include_videos", "false".into()), ("include_hardware", "false".into()), ("max_results", "50000".into())];
        if last > 0 { query.push(("last_appid", last.to_string())); }
        let response = HTTP.get("https://api.steampowered.com/IStoreService/GetAppList/v1/").query(&query).send().await?;
        if !response.status().is_success() { bail!("Steam app list failed ({})", response.status().as_u16()); }
        let body = response.json::<Value>().await?["response"].clone();
        let page = body["apps"].as_array().cloned().unwrap_or_default();
        for app in &page {
            let (id, name) = (js::to_number(&app["appid"]), text(&app["name"]));
            if id > 0.0 && !name.is_empty() { apps.push((id as u64, name)); }
        }
        if !js::truthy(&body["have_more_results"]) || page.is_empty() { break; }
        let next = page.last().map(|app| js::to_number(&app["appid"])).unwrap_or(0.0);
        let next = if body["last_appid"].is_null() { next } else { js::to_number(&body["last_appid"]) } as u64;
        if next == 0 || next <= last { break; }
        last = next;
    }
    *STEAM_APPS.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now() + Duration::from_secs(6 * 3600), apps.clone()));
    Ok(apps)
}

/// TS `fetchWithRetry`: three tries, a server error or a connection error waits and tries again.
async fn get_with_retry(request: impl Fn() -> reqwest::RequestBuilder) -> Result<reqwest::Response> {
    let mut last = anyhow!("request failed");
    for attempt in 1..=3u32 {
        match request().send().await {
            Ok(response) if response.status().is_success() || response.status().as_u16() < 500 => return Ok(response),
            Ok(response) => last = anyhow!("HTTP {}", response.status().as_u16()),
            Err(error) => last = error.into(),
        }
        if attempt < 3 { tokio::time::sleep(Duration::from_millis(750 * u64::from(attempt))).await; }
    }
    Err(last)
}

async fn search_steam_store(name: &str) -> Result<Option<(u64, String)>> {
    let response = get_with_retry(|| HTTP.get("https://store.steampowered.com/api/storesearch/").query(&[("term", name), ("l", "english"), ("cc", "us")])).await?;
    if !response.status().is_success() { return Ok(None); }
    let payload = response.json::<Value>().await?;
    let items = payload["items"].as_array().cloned().unwrap_or_default();
    let wanted = normalize_steam_name(name);
    let pick = |item: &Value| item["id"].as_u64().map(|id| (id, item["name"].as_str().unwrap_or(name).to_owned()));
    let exact = items.iter().find(|item| normalize_steam_name(item["name"].as_str().unwrap_or_default()) == wanted).and_then(pick);
    if exact.is_some() { return Ok(exact); }
    Ok(items.iter().find(|item| { let candidate = normalize_steam_name(item["name"].as_str().unwrap_or_default()); !candidate.is_empty() && !wanted.is_empty() && (candidate.contains(&wanted) || wanted.contains(&candidate)) }).and_then(pick))
}

async fn resolve_steam_app(name: &str, key: &str) -> Option<(u64, String)> {
    let wanted = normalize_steam_name(name);
    match steam_apps(key).await {
        Ok(apps) => if let Some(app) = apps.into_iter().find(|(_, app_name)| normalize_steam_name(app_name) == wanted) { return Some(app); },
        Err(error) => log::notice(&format!("category library Steam app list lookup failed for {name}: {error:#}")),
    }
    match search_steam_store(name).await { Ok(app) => app, Err(error) => { log::notice(&format!("category library Steam store search failed for {name}: {error:#}")); None } }
}

/// TS `ensureSteamWallpaper`: the Steam background as `wallpaper.jpg` (needs the Steam API key).
pub(super) async fn ensure_steam_wallpaper(entry: &mut Value) {
    let settings = library_settings();
    if !js::truthy(&settings["fetch_steam_wallpaper"]) || exists(entry["wallpaper_path"].as_str()) || exists(entry["steam_wallpaper_path"].as_str()) { return; }
    let key = config::integrations::section("steam").await["api_key"].as_str().unwrap_or_default().trim().to_owned();
    if key.is_empty() { return; }
    let name = js::to_string(&entry["name"]);
    let result: Result<()> = async {
        let mut app_id = entry["steam_app_id"].as_u64().filter(|id| *id > 0);
        if app_id.is_none() {
            app_id = resolve_steam_app(&name, &key).await.map(|(id, _)| id);
            if let Some(id) = app_id { entry["steam_app_id"] = json!(id); }
        }
        let Some(app_id) = app_id else { log::notice(&format!("category library Steam app not found for {name}")); return Ok(()) };
        let response = get_with_retry(|| HTTP.get("https://store.steampowered.com/api/appdetails").query(&[("appids", app_id.to_string().as_str()), ("l", "english")])).await?;
        if !response.status().is_success() { bail!("Steam app details failed ({})", response.status().as_u16()); }
        let payload = response.json::<Value>().await?;
        let data = &payload[app_id.to_string()]["data"];
        let source = ["background_raw", "background", "header_image"].iter().map(|key| text(&data[*key])).find(|url| !url.is_empty()).unwrap_or_default();
        if source.is_empty() { return Ok(()); }
        let relative = format!("category_library/{}/wallpaper.jpg", js::to_string(&entry["category_id"]));
        entry["steam_wallpaper_path"] = json!(download_to_asset(&source, &relative).await?);
        entry["steam_wallpaper_url"] = json!(source);
        entry["updated_at"] = json!(now());
        // Saved at once, so a later failure cannot lose the download.
        write_entry(entry);
        assets::emit_update().await;
        log::regular(&format!("category library Steam wallpaper downloaded for {name} ({})", js::to_string(&entry["category_id"])));
        Ok(())
    }.await;
    if let Err(error) = result { log::notice(&format!("category library Steam wallpaper lookup failed for {name}: {error:#}")); }
}

/// The average color of an image as six hex digits (ffmpeg scales it to one pixel).
async fn average_color(file: &Path) -> Result<String> {
    let ffmpeg = settings::section("asset_tune")["ffmpeg_bin"].as_str().filter(|bin| !bin.is_empty()).unwrap_or("ffmpeg").to_owned();
    let output = tokio::process::Command::new(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-i"]).arg(file).args(["-vf", "scale=1:1", "-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"])
        .stdin(std::process::Stdio::null()).output().await?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        bail!("{}", if message.is_empty() { format!("ffmpeg exited with {}", output.status.code().map_or("null".to_owned(), |code| code.to_string())) } else { message });
    }
    if output.stdout.len() < 3 { bail!("ffmpeg returned no RGB pixel"); }
    Ok(output.stdout[..3].iter().map(|byte| format!("{byte:02x}")).collect())
}

/// TS `ensureThemeColor`: the color of the cover when the entry has none.
pub(super) async fn ensure_theme_color(entry: &mut Value) {
    if !js::truthy(&library_settings()["auto_theme_color"]) || js::truthy(&entry["theme_color"]) { return; }
    let Some(cover) = entry["cover_path"].as_str().filter(|path| !path.is_empty()).map(str::to_owned) else { return };
    let name = js::to_string(&entry["name"]);
    let Ok(file) = resolve(&cover) else { return };
    if !file.is_file() { log::notice(&format!("category library color extraction skipped: cover is missing for {name}")); return; }
    match average_color(&file).await { Ok(color) => entry["theme_color"] = json!(color), Err(error) => log::warn(&format!("category library color extraction failed for {name}: {error:#}")) }
}

// ---- website import -------------------------------------------------------------------------

/// The extension of an URL (`.webp`), else `fallback`.
fn url_extension(value: &str, fallback: &str) -> String {
    let path = url::Url::parse(value).map(|url| url.path().to_owned()).unwrap_or_else(|_| value.split('?').next().unwrap_or_default().to_owned());
    let extension = Path::new(&path).extension().map(|extension| format!(".{}", extension.to_string_lossy().to_lowercase()));
    extension.filter(|extension| (2..=9).contains(&extension.len()) && extension[1..].chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())).unwrap_or_else(|| fallback.to_owned())
}

/// TS `importedObsFilters`: `{source uuid: {name, obs_id, filters}}`.
fn imported_filters(sources: &Value) -> Map<String, Value> {
    sources.as_object().into_iter().flatten().filter_map(|(uuid, source)| {
        let uuid = uuid.trim();
        if uuid.is_empty() || !source.is_object() { return None; }
        let name = source.get("name").filter(|v| !v.is_null()).map_or_else(|| uuid.to_owned(), js::to_string);
        let obs_id = ["obs_id", "obsId"].iter().find_map(|key| source.get(*key).filter(|v| !v.is_null())).map_or("default".to_owned(), js::to_string);
        let filters = source.get("filters").filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({}));
        Some((uuid.to_owned(), json!({"name": name, "obs_id": obs_id, "filters": filters})))
    }).collect()
}

fn merge_filters(existing: &Value, incoming: &Map<String, Value>, overwrite: bool) -> Value {
    if overwrite { return Value::Object(incoming.clone()); }
    let mut merged = existing.as_object().cloned().unwrap_or_default();
    for (uuid, source) in incoming { merged.entry(uuid.clone()).or_insert_with(|| source.clone()); }
    Value::Object(merged)
}

async fn import_remote_asset(url: &str, base: &str, fallback: &str, label: &str) -> Result<Option<String>> {
    if url.is_empty() { return Ok(None); }
    match download_to_asset(url, &format!("{base}{}", url_extension(url, fallback))).await {
        Ok(path) => Ok(Some(path)),
        Err(error) if error.downcast_ref::<HttpStatus>().is_some_and(|status| status.0 == 404) => {
            log::notice(&format!("category library website import: skipping 404 {label}: {url}"));
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// TS `getGamesInfoData`: the website's game list.
async fn website_games() -> Result<Vec<Value>> {
    let website = &config::try_get().ok_or_else(|| anyhow!("website getGames returned no game list"))?.api_website;
    if website.url.is_empty() || website.api_slug.is_empty() || website.token.is_empty() { bail!("website getGames returned no game list"); }
    let url = format!("{}{}&token={}&method=getGames", website.url, website.api_slug, website.token);
    log::debug("request website api: getGames");
    let payload = HTTP.get(&url).send().await.and_then(|response| response.error_for_status()).map_err(|error| anyhow!("{}", error.without_url()))?.json::<Value>().await?;
    payload["data"].as_array().cloned().ok_or_else(|| anyhow!("website getGames returned no game list"))
}

fn progress(summary: &Value, current: usize, total: usize, id: Option<&str>, name: Option<&str>, state: &str) {
    let mut summary = summary.clone();
    let errors = summary["errors"].as_array().cloned().unwrap_or_default();
    summary["errors"] = json!(errors[errors.len().saturating_sub(10)..]);
    registry::notify("notify_category_library_import_progress", json!({"current": current, "total": total, "category_id": id, "name": name, "state": state, "summary": summary}));
}

/// Imports one game of the website into `entry`; returns how many files were downloaded and how many were missing.
async fn import_game(entry: &mut Value, game: &Value, existed: bool, overwrite: bool, download: bool, slots: &BTreeSet<String>, label: &str) -> Result<(u32, u32)> {
    let (mut downloaded, mut missing) = (0, 0);
    let id = js::to_string(&entry["category_id"]);
    let game_name = js::to_string(&entry["name"]);
    if overwrite || unset(entry, "name") || js::to_string(&entry["name"]).starts_with("Category ") { entry["name"] = json!(label); }
    if let Some(color) = normalize_hex_color(Some(&game["theme"]["color"])) { if overwrite || unset(entry, "theme_color") { entry["theme_color"] = json!(color); } }
    let css = if game["theme"]["style"].is_null() { String::new() } else { js::to_string(&game["theme"]["style"]) };
    if !css.is_empty() && (overwrite || unset(entry, "custom_css")) { entry["custom_css"] = json!(css); }
    let shop = text(&game["shop_url"]);
    if !shop.is_empty() && (overwrite || unset(entry, "shop_url")) { entry["shop_url"] = json!(shop); }
    static STEAM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)store\.steampowered\.com/app/(\d+)").unwrap());
    if let Some(app) = STEAM.captures(&shop).and_then(|captures| captures[1].parse::<u64>().ok()) { if overwrite || unset(entry, "steam_app_id") { entry["steam_app_id"] = json!(app); } }
    let fallback = ["use_as_media_fallback", "useAsMediaFallback", "media_fallback"].iter().find_map(|key| game.get(*key).filter(|v| !v.is_null()));
    if let Some(flag) = fallback { if overwrite || !existed { entry["use_as_media_fallback"] = json!(js::truthy(flag)); } }
    let filters = imported_filters(&game["sources"]);
    if !filters.is_empty() { entry["obs_filters"] = merge_filters(&entry["obs_filters"], &filters, overwrite); }
    if overwrite || !existed || entry["channel_points"].as_array().is_none_or(Vec::is_empty) { entry["channel_points"] = Value::Array(names(&game["channel_points"], &["name", "label"])); }
    if overwrite || !existed || entry["blocked_channel_points"].as_array().is_none_or(Vec::is_empty) { entry["blocked_channel_points"] = Value::Array(names(&game["blocked_channel_points"], &["name", "label"])); }

    if download {
        let cover = text(&game["media"]["cover"]);
        if !cover.is_empty() && (overwrite || unset(entry, "cover_path") || !exists(entry["cover_path"].as_str())) {
            match import_remote_asset(&cover, &format!("category_library/{id}/cover-import"), ".webp", &format!("{game_name} cover")).await? {
                Some(path) => { entry["cover_path"] = json!(path); entry["cover_url"] = json!(cover); downloaded += 1; }
                None => missing += 1,
            }
        }
        // The animated wallpaper first; a 404 there still allows the static one.
        if overwrite || unset(entry, "wallpaper_path") || !exists(entry["wallpaper_path"].as_str()) {
            for (what, key) in [("animated wallpaper", "animated_background"), ("static wallpaper", "static_background")] {
                let url = text(&game["media"][key]);
                if url.is_empty() { continue; }
                match import_remote_asset(&url, &format!("category_library/{id}/wallpaper-import"), ".webp", &format!("{game_name} {what}")).await? {
                    Some(path) => { entry["wallpaper_path"] = json!(path); entry["wallpaper_url"] = json!(url); downloaded += 1; break; }
                    None => missing += 1,
                }
            }
        }
        let mut media: Vec<Value> = entry["custom_media"].as_array().cloned().unwrap_or_default();
        for name in ["horizontal", "vertical"] {
            if !slots.contains(name) { continue; }
            let url = text(&game["media"]["source_backgrounds"][name]);
            if url.is_empty() { continue; }
            let current = media.iter().find(|item| item["name"] == name).and_then(|item| item["path"].as_str()).map(str::to_owned);
            if !overwrite && exists(current.as_deref()) { continue; }
            match import_remote_asset(&url, &format!("category_library/{id}/custom-{name}"), ".webm", &format!("{game_name} {name}")).await? {
                Some(path) => {
                    match media.iter_mut().find(|item| item["name"] == name) { Some(item) => item["path"] = json!(path), None => media.push(json!({"name": name, "path": path})) }
                    downloaded += 1;
                }
                None => missing += 1,
            }
        }
        entry["custom_media"] = Value::Array(media);
    } else {
        // The source URLs stay visible even without a download.
        let cover = text(&game["media"]["cover"]);
        if !cover.is_empty() && (overwrite || unset(entry, "cover_url")) { entry["cover_url"] = json!(cover); }
        let wallpaper = [text(&game["media"]["animated_background"]), text(&game["media"]["static_background"])].into_iter().find(|url| !url.is_empty()).unwrap_or_default();
        if !wallpaper.is_empty() && (overwrite || unset(entry, "wallpaper_url")) { entry["wallpaper_url"] = json!(wallpaper); }
    }
    // The website does not always know the color: take it from the cover.
    if unset(entry, "theme_color") && !unset(entry, "cover_path") {
        ensure_theme_color(entry).await;
        if let Some(color) = entry["theme_color"].as_str() { log::regular(&format!("category library website import: generated color #{color} for {game_name}")); }
    }
    Ok((downloaded, missing))
}

/// TS `importCategoryLibraryFromWebsite`.
pub(super) async fn import_website(options: &Value) -> Result<Value> {
    let option = |snake: &str, camel: &str| options.get(snake).filter(|v| !v.is_null()).or_else(|| options.get(camel).filter(|v| !v.is_null()));
    let overwrite = js::truthy(&options["overwrite"]);
    let download = !(option("download_media", "downloadMedia").is_some_and(|flag| *flag == json!(false)));
    let requested_fallback = option("fallback_category_id", "fallbackCategoryId").map(|id| js::to_string(id).trim().to_owned()).unwrap_or_default();
    let games = website_games().await?;
    let slots: BTreeSet<String> = media_slots(&library_settings()).iter().filter_map(|slot| slot["name"].as_str().map(str::to_owned)).collect();
    let previous_fallback = library().categories.values().find(|item| js::truthy(&item["use_as_media_fallback"])).map(|item| js::to_string(&item["category_id"])).unwrap_or_default();
    let total = games.len();
    let mut summary = json!({"total": total, "imported": 0, "created": 0, "updated": 0, "skipped": 0, "failed": 0, "downloaded": 0, "not_found": 0, "errors": []});
    let bump = |summary: &mut Value, key: &str, by: u64| { summary[key] = json!(summary[key].as_u64().unwrap_or(0) + by); };
    log::regular(&format!("category library website import: starting {total} categories{}", if download { " with media" } else { " without media" }));

    for (index, game) in games.iter().enumerate() {
        let position = index + 1;
        let mut category_id = String::new();
        let mut game_name = text(&game["game_name"]);
        let result: Result<()> = async {
            category_id = safe_id(Some(&game["game_id"]))?;
            if game_name.is_empty() { game_name = format!("Category {category_id}"); }
            log::regular(&format!("category library website import [{position}/{total}]: {game_name} ({category_id})"));
            progress(&summary, position, total, Some(&category_id), Some(&game_name), "processing");
            let existing = entry(&category_id);
            let existed = existing.is_some();
            let mut current = match existing {
                Some(existing) => existing,
                None => normalize_entry(&json!({"category_id": category_id, "name": game_name, "custom_media": [], "obs_filters": {}, "use_as_media_fallback": false}), None)?,
            };
            let (downloaded, missing) = import_game(&mut current, game, existed, overwrite, download, &slots, &game_name).await?;
            current["updated_at"] = json!(now());
            let normalized = normalize_entry(&current, Some(&current))?;
            store_entry(&normalized);
            // Saved per category: an interrupted import keeps what is done.
            write_entry(&normalized);
            bump(&mut summary, "downloaded", u64::from(downloaded));
            bump(&mut summary, "not_found", u64::from(missing));
            bump(&mut summary, "imported", 1);
            bump(&mut summary, if existed { "updated" } else { "created" }, 1);
            progress(&summary, position, total, Some(&category_id), Some(&game_name), "done");
            Ok(())
        }.await;
        if let Err(error) = result {
            bump(&mut summary, "failed", 1);
            let id = if category_id.is_empty() { text(&game["game_id"]) } else { category_id.clone() };
            summary["errors"].as_array_mut().expect("errors").push(json!({"category_id": if id.is_empty() { Value::Null } else { json!(id) }, "name": if game_name.is_empty() { Value::Null } else { json!(game_name) }, "error": error.to_string()}));
            log::warn(&format!("category library website import [{position}/{total}] failed for {}: {error:#}", if !game_name.is_empty() { &game_name } else if !category_id.is_empty() { &category_id } else { "unknown" }));
            progress(&summary, position, total, Some(&category_id), Some(&game_name), "failed");
        }
    }

    // An explicit option wins, else the fallback chosen before; the result has exactly one.
    {
        let mut library = library();
        let fallback = [requested_fallback, previous_fallback].into_iter().find(|id| !id.is_empty())
            .or_else(|| library.categories.values().find(|item| js::truthy(&item["use_as_media_fallback"])).map(|item| js::to_string(&item["category_id"])));
        if let Some(id) = fallback.filter(|id| library.categories.contains_key(id)) {
            for entry in library.categories.values_mut() { entry["use_as_media_fallback"] = json!(entry["category_id"].as_str() == Some(id.as_str())); write_entry(entry); }
            log::regular(&format!("category library website import: media fallback is {} ({id})", js::to_string(&library.categories[&id]["name"])));
        }
        write_library(&library);
    }
    assets::emit_update().await;
    if let Some(active) = active_entry() { apply_active(&active).await; }
    publish().await;
    log::regular(&format!("category library website import complete: {}/{total} imported, {} created, {} updated, {} media downloaded, {} 404 skipped, {} failed",
        summary["imported"], summary["created"], summary["updated"], summary["downloaded"], summary["not_found"], summary["failed"]));
    progress(&summary, total, total, None, None, "complete");
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steam_names_are_compared_loosely() {
        assert_eq!(normalize_steam_name("The Game™: Part-2"), "the game part 2");
        assert_eq!(normalize_steam_name("  "), "");
    }

    #[test]
    fn url_extensions_and_filters() {
        assert_eq!(url_extension("https://x.test/a/b.WEBM?x=1", ".bin"), ".webm");
        assert_eq!(url_extension("https://x.test/a/b", ".webp"), ".webp");
        assert_eq!(url_extension("a/b.jpeg?x", ".bin"), ".jpeg");
        let sources = json!({"u1": {"name": "Cam", "filters": {"f": 1}}, " ": {}, "u2": 5});
        let incoming = imported_filters(&sources);
        assert_eq!(incoming.keys().collect::<Vec<_>>(), ["u1"]);
        assert_eq!(incoming["u1"], json!({"name": "Cam", "obs_id": "default", "filters": {"f": 1}}));
        let existing = json!({"u1": {"name": "Own"}});
        assert_eq!(merge_filters(&existing, &incoming, false)["u1"]["name"], "Own");
        assert_eq!(merge_filters(&existing, &incoming, true)["u1"]["name"], "Cam");
    }
}
