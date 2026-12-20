//! The theme color and the game info the overlay shows (TS GameHelper, ThemeTask, EditColorApi).
//! PORT-LINK(wled): `setLedColor()` after the manual color is reset.
use crate::{abstracts::{api::FnApi, macro_task::{MacroTask, TaskFuture, Variables}}, category, config::settings, internal::log, macros::{self, js},
    server::{apis::register, registry}, twitch::data};
use serde_json::{json, Value};
use std::sync::{LazyLock, Mutex, MutexGuard};

struct Game { data: Value, manual: String, id: u64 }

static GAME: LazyLock<Mutex<Game>> = LazyLock::new(|| Mutex::new(Game { data: json!({"theme": {}}), manual: String::new(), id: 0 }));

fn game() -> MutexGuard<'static, Game> { GAME.lock().unwrap_or_else(|e| e.into_inner()) }

/// TS `applyManualAndDefaultColor`: the manual color wins, an empty one falls back to the default.
fn with_color(data: &Value, manual: &str, default: &str) -> Value {
    let mut data = if data.is_object() { data.clone() } else { json!({}) };
    if !data["theme"].is_object() { data["theme"] = json!({}); }
    if !manual.is_empty() {
        data["theme"]["color"] = json!(format!("#{manual}"));
        data["color"] = json!(format!("#{manual}"));
    }
    if !js::truthy(&data["theme"]["color"]) {
        data["theme"]["color"] = json!(format!("#{default}"));
        data["color"] = json!(format!("#{default}"));
    }
    json!({"data": data, "manual": manual})
}

/// TS `getGameInfo` / `getRawGameInfo` (both hold the same data here).
pub fn game_info() -> Value {
    let default = settings::section("theme")["default_color"].as_str().unwrap_or("ff9800").to_owned();
    let game = game();
    with_color(&game.data, &game.manual, &default)
}

/// The `gameinfo` and `theme` roots of the template context (TS `getTemplateVariables`).
fn template_theme() -> (Value, Value) {
    let manual = game().manual.trim().to_owned();
    let info = game_info()["data"].clone();
    let category_color = category::active_entry().and_then(|entry| entry["theme_color"].as_str().map(|color| color.trim().to_owned())).unwrap_or_default();
    let text = |value: &Value| if value.is_null() { String::new() } else { js::to_string(value) };
    let color = {
        let raw = text(&info["theme"]["color"]);
        let raw = if raw.is_empty() { text(&info["color"]) } else { raw };
        let raw = raw.trim().to_owned();
        if raw.is_empty() { String::new() } else { format!("#{}", raw.trim_start_matches('#')) }
    };
    let hash = |hex: &str| if hex.is_empty() { String::new() } else { format!("#{}", hex.trim_start_matches('#')) };
    let source = if !manual.is_empty() { "manual" } else if !category_color.is_empty() { "category" } else { "default" };
    let style = text(&info["theme"]["style"]);
    let theme = json!({
        "color": color, "color_hex": color.trim_start_matches('#'), "style": style, "css": style, "source": source,
        "manual": hash(&manual), "manual_hex": manual.trim_start_matches('#'), "manual_active": !manual.is_empty(),
        "category": hash(&category_color), "category_hex": category_color.trim_start_matches('#'), "category_active": !category_color.is_empty(),
        "game_id": if info["game_id"].is_null() { json!(0) } else { info["game_id"].clone() },
        "game_name": if info["game_name"].is_null() { json!("") } else { info["game_name"].clone() },
    });
    (info, theme)
}

pub fn register_context() {
    macros::context::register("gameinfo", |_| template_theme().0);
    macros::context::register("theme", |_| template_theme().1);
}

/// TS `getCurrentGameId`: the category the theme was last built for.
pub fn current_game_id() -> u64 { game().id }

/// TS `fetchGameInfo`: builds the theme from the active library category, else from the Twitch category.
pub async fn fetch() {
    log::regular("fetch theme from category library");
    let twitch = data::cached_category();
    let library = settings::section("category_library");
    let enabled = js::truthy(&library["enabled"]);
    let entry = if enabled { category::active_entry() } else { None };
    let text = |value: Option<&Value>| value.filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default().trim().to_owned();
    let category_id = text(entry.as_ref().and_then(|entry| entry.get("category_id")).or_else(|| twitch.as_ref().and_then(|category| category.get("id"))));
    let category_name = text(entry.as_ref().and_then(|entry| entry.get("name")).or_else(|| twitch.as_ref().and_then(|category| category.get("name"))));
    let color = entry.as_ref().and_then(|entry| entry["theme_color"].as_str()).filter(|color| !color.is_empty())
        .map(|color| format!("#{}", color.trim_start_matches('#'))).unwrap_or_default();
    let id = if category_id.is_empty() { 0 } else { category_id.parse::<u64>().unwrap_or(0) };
    let info = json!({
        "game_id": id,
        "game_name": category_name,
        "theme": {"color": color, "style": if enabled { json!(entry.as_ref().map(|entry| js::to_string(&entry["custom_css"])).filter(|css| css != "undefined").unwrap_or_default()) } else { json!("") }},
        "color": color,
        "media": if enabled { json!({"cover": entry.as_ref().map_or(Value::Null, |entry| entry["cover_path"].clone())}) } else { json!({}) },
    });
    let mut game = game();
    game.data = info;
    game.id = id;
}

/// TS `pushGameInfo`.
pub fn push() { registry::notify("notify_game_update", game_info()); }

/// TS `setManualColor`: a color sets it, nothing resets it.
pub fn set_manual_color(color: Option<&str>) {
    match color.filter(|color| !color.is_empty()) {
        Some(color) => { log::regular(&format!("set manual theme color: {color}")); game().manual = color.to_owned(); }
        None => { log::regular("reset manual theme color"); game().manual.clear(); }
    }
}

/// `set_manual_color` followed by `push`, the way most callers use it.
pub fn show_color(color: Option<&str>) { set_manual_color(color); push(); }

struct ThemeMacroTask;
impl MacroTask for ThemeMacroTask {
    fn channel(&self) -> &'static str { "theme" }
    fn handle<'a>(&'a self, method: &'a str, data: Value, _variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            match method {
                "set_color" => {
                    let color = data.get("color").filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default().trim().trim_start_matches('#').to_ascii_lowercase();
                    if color.len() != 6 || !color.chars().all(|c| c.is_ascii_hexdigit()) { return Ok(()); }
                    show_color(Some(&color));
                    Ok(())
                }
                "restore_color" => { show_color(None); Ok(()) }
                _ => Ok(()),
            }
        })
    }
}

pub fn register_task() { macros::register_task(ThemeMacroTask); }

pub fn register_apis() -> Result<(), String> {
    register(FnApi::post("theme/edit_color", "set_color", |data| async move {
        show_color(data.get("color").filter(|v| js::truthy(v)).map(js::to_string).as_deref());
        Value::Null
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_color_beats_the_theme_and_empty_falls_back() {
        let themed = json!({"theme": {"color": "#112233"}, "color": "#112233"});
        assert_eq!(with_color(&themed, "", "ff9800")["data"]["color"], "#112233");
        assert_eq!(with_color(&themed, "abcdef", "ff9800")["data"]["theme"]["color"], "#abcdef");
        let empty = with_color(&json!({"theme": {"color": ""}}), "", "ff9800");
        assert_eq!((empty["data"]["color"].clone(), empty["manual"].clone()), (json!("#ff9800"), json!("")));
        assert_eq!(with_color(&json!({}), "", "ff9800")["data"]["theme"]["color"], "#ff9800");
    }
}
