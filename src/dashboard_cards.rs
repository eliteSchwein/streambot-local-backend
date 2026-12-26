//! Dashboard cards that the user builds: files in `dashboard_cards/` with a list of ready-made
//! controls. A control stores its value in a bot variable, so overlays and macros see it and it
//! survives a restart, and can run a macro. Cards contain no code.
use crate::{
    database::interaction_log::track_variable,
    abstracts::api::{api_error, FnApi},
    config::managed::{normalize_path, write_atomic, Folder, Spec},
    internal::log,
    macros, server::{apis::register, registry}, variables,
};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{collections::HashSet, path::Path, sync::{LazyLock, Mutex, MutexGuard}};

const SPEC: Spec = Spec { folder: "dashboard_cards", label: "dashboard card", extensions: &["yaml", "yml", "json"] };
const MAX_CONTROLS: usize = 50;
const MAX_OPTIONS: usize = 200;
const MAX_TEXT: usize = 2000;

#[cfg(not(test))]
fn folder() -> Folder { Folder::new(SPEC) }

/// Tests never see the real config: they work in one temp folder.
#[cfg(test)]
fn folder() -> Folder {
    static ROOT: LazyLock<std::path::PathBuf> = LazyLock::new(|| std::env::temp_dir().join(format!("streambot-dashboard-cards-test-{}", uuid::Uuid::new_v4())));
    Folder::at(ROOT.clone(), SPEC)
}

// ---- format ---------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind { Button, Picker, Switch, Slider, Text, Color, Value }

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PickerOption {
    value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    /// A picture of the media folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    color: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Control {
    id: String,
    #[serde(rename = "type")]
    kind: Kind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    icon: Option<String>,
    /// A picture of the media folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    color: Option<String>,
    /// The bot variable that holds the value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    variable: Option<String>,
    /// The macro that runs with the variables `value`, `card` and `control`.
    #[serde(default, rename = "macro", skip_serializing_if = "Option::is_none")]
    macro_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    options: Vec<PickerOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    step: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Card {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    icon: Option<String>,
    controls: Vec<Control>,
}

/// `#rgb`, `#rrggbb` or `#rrggbbaa`: colors end up in the style of the panel.
fn is_color(text: &str) -> bool {
    text.strip_prefix('#').is_some_and(|digits| matches!(digits.len(), 3 | 6 | 8) && digits.chars().all(|digit| digit.is_ascii_hexdigit()))
}

fn is_icon(text: &str) -> bool {
    text.strip_prefix("mdi-").is_some_and(|name| !name.is_empty() && name.chars().all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-'))
}

fn check_looks(icon: Option<&str>, color: Option<&str>) -> Result<()> {
    if let Some(icon) = icon.filter(|icon| !is_icon(icon)) { bail!("icon must be a Material Design icon such as mdi-image, not {icon:?}"); }
    if let Some(color) = color.filter(|color| !is_color(color)) { bail!("color must look like #ff8800, not {color:?}"); }
    Ok(())
}

fn check_image(image: Option<&str>) -> Result<()> {
    if let Some(image) = image && (image.contains("://") || normalize_path(image, "image")?.is_empty()) {
        bail!("image must be a file of the media folder, not {image:?}");
    }
    Ok(())
}

impl PickerOption {
    fn check(&self) -> Result<()> {
        if self.value.trim().is_empty() { bail!("every option needs a value"); }
        check_looks(None, self.color.as_deref())?;
        check_image(self.image.as_deref())
    }
}

impl Control {
    fn range(&self) -> (f64, f64) { (self.min.unwrap_or(0.0), self.max.unwrap_or(100.0)) }

    fn check(&self) -> Result<()> {
        if self.id.is_empty() || !self.id.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-')) { bail!("id must only have letters, digits, _ and -"); }
        check_looks(self.icon.as_deref(), self.color.as_deref())?;
        check_image(self.image.as_deref())?;
        let (variable, macro_name) = (self.variable.as_deref(), self.macro_name.as_deref());
        // Templates and overlays read a dot as a path into the value.
        if variable.is_some_and(|name| name.trim().is_empty() || name.contains('.')) { bail!("variable must not be empty or contain a dot"); }
        if macro_name.is_some_and(|name| name.trim().is_empty()) { bail!("macro must not be empty"); }
        match self.kind {
            Kind::Button if macro_name.is_none() => bail!("a button needs a macro"),
            Kind::Button if variable.is_some() => bail!("a button has no value, so it cannot have a variable"),
            Kind::Value if variable.is_none() => bail!("a value needs the variable to show"),
            Kind::Value if macro_name.is_some() => bail!("a value only shows something, so it cannot have a macro"),
            _ if variable.is_none() && macro_name.is_none() => bail!("a variable or a macro is required"),
            _ => {}
        }
        if self.kind != Kind::Button && self.image.is_some() { bail!("only a button and the options of a picker have an image"); }
        if self.kind != Kind::Picker && !self.options.is_empty() { bail!("only a picker has options"); }
        if self.kind != Kind::Slider && (self.min.is_some() || self.max.is_some() || self.step.is_some()) { bail!("only a slider has min, max and step"); }
        if self.kind == Kind::Picker {
            if self.options.is_empty() { bail!("a picker needs options"); }
            if self.options.len() > MAX_OPTIONS { bail!("a picker can have at most {MAX_OPTIONS} options"); }
            let mut seen = HashSet::new();
            for option in &self.options {
                option.check()?;
                if !seen.insert(&option.value) { bail!("the option {:?} exists twice", option.value); }
            }
        }
        if self.kind == Kind::Slider {
            let (min, max) = self.range();
            if !min.is_finite() || !max.is_finite() || min >= max { bail!("min must be lower than max"); }
            if self.step.is_some_and(|step| !step.is_finite() || step <= 0.0) { bail!("step must be greater than 0"); }
        }
        Ok(())
    }

    /// The value the control stores and hands to its macro.
    fn accept(&self, value: &Value) -> Result<Value> {
        let text = || value.as_str().ok_or_else(|| anyhow!("the value must be a text"));
        Ok(match self.kind {
            Kind::Button => Value::Null,
            Kind::Value => bail!("this control only shows a value"),
            Kind::Switch => json!(value.as_bool().ok_or_else(|| anyhow!("the value must be true or false"))?),
            Kind::Slider => {
                let (min, max) = self.range();
                let number = value.as_f64().ok_or_else(|| anyhow!("the value must be a number"))?;
                if number < min || number > max { bail!("the value must be between {min} and {max}"); }
                macros::js::number(number)
            }
            Kind::Picker => {
                let text = text()?;
                if !self.options.iter().any(|option| option.value == text) { bail!("the picker has no option {text:?}"); }
                json!(text)
            }
            Kind::Color => {
                let text = text()?;
                if !is_color(text) { bail!("the value must be a color such as #ff8800"); }
                json!(text)
            }
            Kind::Text => {
                let text = text()?;
                if text.chars().count() > MAX_TEXT { bail!("the text can have at most {MAX_TEXT} characters"); }
                json!(text)
            }
        })
    }
}

impl Card {
    fn read(config: Value) -> Result<Self> {
        let card: Self = serde_json::from_value(config)?;
        if card.name.trim().is_empty() { bail!("name is required"); }
        check_looks(card.icon.as_deref(), None)?;
        if card.controls.is_empty() { bail!("a card needs at least one control"); }
        if card.controls.len() > MAX_CONTROLS { bail!("a card can have at most {MAX_CONTROLS} controls"); }
        let mut seen = HashSet::new();
        for control in &card.controls {
            control.check().with_context(|| format!("control {:?}", control.id))?;
            if !seen.insert(&control.id) { bail!("the control id {:?} exists twice", control.id); }
        }
        Ok(card)
    }
}

fn read_card(path: &Path) -> Result<Card> { Card::read(Folder::parse(path, &std::fs::read_to_string(path)?)?) }

fn declared_name(path: &Path) -> Option<String> { read_card(path).ok().map(|card| card.name) }

// ---- state ----------------------------------------------------------------------------------

/// `(path below the folder, card)`, sorted by path. The path is what the dashboard layout remembers.
static CARDS: LazyLock<Mutex<Vec<(String, Card)>>> = LazyLock::new(Default::default);

fn cards() -> MutexGuard<'static, Vec<(String, Card)>> { CARDS.lock().unwrap_or_else(|error| error.into_inner()) }

fn to_json(file: &str, card: &Card) -> Value {
    let mut result = json!(card);
    result["file"] = json!(file);
    result
}

fn items() -> Vec<Value> { cards().iter().map(|(file, card)| to_json(file, card)).collect() }

/// Reads every file of the folder; a broken one is skipped.
pub fn load() {
    let folder = folder();
    if let Err(error) = std::fs::create_dir_all(folder.root()) { log::warn(&format!("cannot create the dashboard card folder: {error}")); }
    let loaded: Vec<(String, Card)> = folder.walk(folder.root()).into_iter().filter_map(|path| match read_card(&path) {
        Ok(card) => Some((folder.relative(&path), card)),
        Err(error) => { log::warn(&format!("failed to load dashboard card {}: {error:#}", path.display())); None }
    }).collect();
    log::regular(&format!("loaded {} dashboard cards", loaded.len()));
    *cards() = loaded;
    registry::notify("notify_dashboard_cards_update", json!({"cards": items()}));
}

/// The cards with the current value of every control that has a variable.
async fn list_with_values() -> Value {
    let values = variables::all().await;
    let mut items = items();
    for control in items.iter_mut().filter_map(|card| card["controls"].as_array_mut()).flatten() {
        let Some(value) = control["variable"].as_str().map(|variable| values.get(variable).cloned()) else { continue };
        control["current_value"] = json!(value);
    }
    json!({"cards": items})
}

// ---- running --------------------------------------------------------------------------------

/// Uses a control: stores the value, then runs the macro and waits for it.
async fn run(card: &str, control: &str, value: &Value) -> Result<Value> {
    let (name, control) = {
        let cards = cards();
        let (_, card) = cards.iter().find(|(file, _)| file == card).ok_or_else(|| anyhow!("dashboard card not found: {card:?}"))?;
        let control = card.controls.iter().find(|entry| entry.id == control).ok_or_else(|| anyhow!("the card has no control {control:?}"))?;
        (card.name.clone(), control.clone())
    };
    let value = control.accept(value)?;
    // Checked first, so that a missing macro changes nothing.
    if let Some(macro_name) = &control.macro_name && macros::store::get_or_load(macro_name).await.is_none() {
        bail!("macro not found: {macro_name:?}");
    }
    let event_uuid = format!("dashboard_card_{}", uuid::Uuid::new_v4());
    if let Some(variable) = &control.variable {
        track_variable(variable, &format!("dashboard card: {name}"), Some(event_uuid.clone()), variables::set(variable, value.clone(), true)).await?;
    }
    if let Some(macro_name) = &control.macro_name {
        let mut arguments = Map::new();
        arguments.insert("eventUuid".into(), json!(event_uuid));
        arguments.insert("card".into(), json!(name));
        arguments.insert("control".into(), json!(control.id));
        arguments.insert("value".into(), value.clone());
        macros::trigger(macro_name, arguments).await;
    }
    Ok(json!({"value": value}))
}

// ---- files ----------------------------------------------------------------------------------

async fn blocking(work: impl FnOnce() -> Result<Value> + Send + 'static) -> Value {
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => api_error(format!("{error:#}")),
        Err(error) => api_error(format!("file task failed: {error}")),
    }
}

fn changed() {
    load();
    // Reads the real config.
    #[cfg(not(test))]
    crate::system::storage::emit_update();
}

/// Writes the text as it is, so comments stay.
fn edit_file(input: &str, content: &str) -> Result<Value> {
    let folder = folder();
    let path = folder.resolve_editable(input, declared_name)?;
    if !folder.is_managed(&path) { bail!("dashboard card file must be .yaml, .yml or .json"); }
    Card::read(Folder::parse(&path, content)?)?;
    write_atomic(&path, content)?;
    changed();
    Ok(json!({"path": folder.relative(&path)}))
}

/// Saves a card given as JSON. Without a path it becomes a new file named like the card.
fn save_card(input: &str, card: Value) -> Result<Value> {
    let card = Card::read(card)?;
    let folder = folder();
    let path = if input.is_empty() {
        let stem = crate::config::managed::sanitize_file_name(&card.name, "card");
        let path = folder.resolve(&format!("{stem}.yaml"))?;
        if path.exists() { bail!("a dashboard card file {stem}.yaml already exists"); }
        path
    } else { folder.resolve(input)? };
    if !folder.is_managed(&path) { bail!("dashboard card file must be .yaml, .yml or .json"); }
    let content = if Folder::is_json(&path) { format!("{}\n", serde_json::to_string_pretty(&card)?) } else { serde_saphyr::to_string(&card)? };
    // What is written must be readable again.
    if Card::read(Folder::parse(&path, &content)?)? != card { bail!("the card cannot be written as a file"); }
    write_atomic(&path, &content)?;
    changed();
    let file = folder.relative(&path);
    Ok(json!({"path": file, "card": to_json(&file, &card)}))
}

/// Only files: a folder may hold more than the caller knows.
fn delete_file(input: &str) -> Result<Value> {
    let folder = folder();
    let path = folder.resolve_existing(input, declared_name)?;
    if !path.is_file() || !folder.is_managed(&path) { bail!("dashboard card file not found"); }
    std::fs::remove_file(&path)?;
    changed();
    Ok(json!({"path": folder.relative(&path)}))
}

fn move_file(source: &str, target: &str) -> Result<Value> {
    let folder = folder();
    if !folder.is_managed(Path::new(target)) { bail!("dashboard card file must be .yaml, .yml or .json"); }
    let (from, to) = folder.rename(source, target)?;
    changed();
    Ok(json!({"source": folder.relative(&from), "target": folder.relative(&to)}))
}

// ---- APIs -----------------------------------------------------------------------------------

fn text(data: &Value, key: &str) -> String { data[key].as_str().unwrap_or_default().to_owned() }

pub fn register_apis() -> Result<(), String> {
    register(FnApi::post("dashboard_card/cards", "dashboard_card_cards", |_| async { list_with_values().await }))?;
    register(FnApi::post("dashboard_card/list", "dashboard_card_list", |data| async move {
        let path = text(&data, "path");
        blocking(move || Ok(json!({"path": path, "files": folder().list(&path)?}))).await
    }))?;
    register(FnApi::post("dashboard_card/read", "dashboard_card_read", |data| async move {
        let path = text(&data, "path");
        blocking(move || folder().read(&path, declared_name)).await
    }))?;
    register(FnApi::post("dashboard_card/edit", "dashboard_card_edit", |data| async move {
        let (path, content) = (text(&data, "path"), text(&data, "content"));
        blocking(move || edit_file(&path, &content)).await
    }))?;
    register(FnApi::post("dashboard_card/save", "dashboard_card_save", |data| async move {
        let (path, card) = (text(&data, "path"), data["card"].clone());
        blocking(move || save_card(&path, card)).await
    }))?;
    register(FnApi::post("dashboard_card/delete", "dashboard_card_delete", |data| async move {
        let path = text(&data, "path");
        blocking(move || delete_file(&path)).await
    }))?;
    register(FnApi::post("dashboard_card/move", "dashboard_card_move", |data| async move {
        let (source, target) = (text(&data, "source"), text(&data, "target"));
        blocking(move || move_file(&source, &target)).await
    }))?;
    register(FnApi::post("dashboard_card/run", "dashboard_card_run", |data| async move {
        run(&text(&data, "card"), &text(&data, "control"), &data["value"]).await.unwrap_or_else(|error| api_error(format!("{error:#}")))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tests share the folder and the loaded cards.
    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn background() -> Value {
        json!({"name": "Stream background", "icon": "mdi-image", "controls": [
            {"id": "background", "type": "picker", "variable": "card_test_background", "options": [{"value": "forest", "label": "Forest", "image": "bg/forest.webp"}, {"value": "space", "color": "#102030"}]},
        ]})
    }

    fn control(config: Value) -> Result<Control> {
        let mut card = Card::read(json!({"name": "a", "controls": [config]}))?;
        Ok(card.controls.remove(0))
    }

    #[test]
    fn cards_are_validated() {
        assert!(Card::read(background()).is_ok());
        for wrong in [
            json!({}), json!([]), json!({"name": " ", "controls": [{"id": "a", "type": "button", "macro": "m"}]}), json!({"name": "a", "controls": []}),
            json!({"name": "a", "html": "<b>", "controls": [{"id": "a", "type": "button", "macro": "m"}]}),
            json!({"name": "a", "controls": [{"id": "a", "type": "button", "macro": "m"}, {"id": "a", "type": "button", "macro": "m"}]}),
        ] { assert!(Card::read(wrong.clone()).is_err(), "{wrong}"); }
        for wrong in [
            json!({"id": "a", "type": "html"}), json!({"id": "a b", "type": "button", "macro": "m"}), json!({"id": "a", "type": "button"}), json!({"id": "a", "type": "button", "macro": "m", "variable": "v"}),
            json!({"id": "a", "type": "switch"}), json!({"id": "a", "type": "switch", "variable": "a.b"}), json!({"id": "a", "type": "switch", "variable": " "}), json!({"id": "a", "type": "value"}),
            json!({"id": "a", "type": "value", "variable": "v", "macro": "m"}), json!({"id": "a", "type": "picker", "variable": "v"}), json!({"id": "a", "type": "text", "variable": "v", "options": [{"value": "x"}]}),
            json!({"id": "a", "type": "picker", "variable": "v", "options": [{"value": "x"}, {"value": "x"}]}), json!({"id": "a", "type": "slider", "variable": "v", "min": 5, "max": 5}),
            json!({"id": "a", "type": "slider", "variable": "v", "step": 0}), json!({"id": "a", "type": "text", "variable": "v", "max": 5}), json!({"id": "a", "type": "color", "variable": "v", "color": "red;x"}),
            json!({"id": "a", "type": "button", "macro": "m", "icon": "x\" onload"}),
        ] { assert!(control(wrong.clone()).is_err(), "{wrong}"); }
        for image in ["../secret.png", "https://example.com/a.png", ""] {
            assert!(control(json!({"id": "a", "type": "picker", "variable": "v", "options": [{"value": "x", "image": image}]})).is_err(), "{image}");
            assert!(control(json!({"id": "a", "type": "button", "macro": "m", "image": image})).is_err(), "{image}");
        }
        assert_eq!(control(json!({"id": "a", "type": "button", "macro": "m", "image": "bg/forest.webp"})).unwrap().image.as_deref(), Some("bg/forest.webp"));
        assert!(control(json!({"id": "a", "type": "switch", "variable": "v", "image": "bg/forest.webp"})).is_err());
        assert_eq!(format!("{:#}", control(json!({"id": "go", "type": "button"})).unwrap_err()), "control \"go\": a button needs a macro");
    }

    #[test]
    fn values_must_fit_the_control() {
        let accepts = |config: Value, value: Value| control(config).unwrap().accept(&value).ok();
        let slider = json!({"id": "a", "type": "slider", "variable": "v", "min": -1, "max": 1});
        assert_eq!(accepts(slider.clone(), json!(0.5)), Some(json!(0.5)));
        assert_eq!(accepts(slider.clone(), json!(1)), Some(json!(1)));
        for wrong in [json!(2), json!("1"), Value::Null] { assert_eq!(accepts(slider.clone(), wrong), None); }
        let picker = background()["controls"][0].clone();
        assert_eq!((accepts(picker.clone(), json!("space")), accepts(picker, json!("sea"))), (Some(json!("space")), None));
        let switch = json!({"id": "a", "type": "switch", "variable": "v"});
        assert_eq!((accepts(switch.clone(), json!(false)), accepts(switch, json!("true"))), (Some(json!(false)), None));
        let color = json!({"id": "a", "type": "color", "variable": "v"});
        assert_eq!((accepts(color.clone(), json!("#aBc")), accepts(color, json!("red"))), (Some(json!("#aBc")), None));
        let text = json!({"id": "a", "type": "text", "variable": "v"});
        assert_eq!((accepts(text.clone(), json!("")), accepts(text, json!("x".repeat(MAX_TEXT + 1)))), (Some(json!("")), None));
        assert_eq!(accepts(json!({"id": "a", "type": "value", "variable": "v"}), json!("x")), None);
    }

    #[tokio::test]
    async fn files_are_saved_moved_and_deleted() {
        let _serial = SERIAL.lock().await;
        let saved = save_card("", background()).unwrap();
        assert_eq!(saved["path"], "Stream_background.yaml");
        assert_eq!(registry::get().snapshot("notify_dashboard_cards_update").unwrap()["cards"][0], saved["card"]);
        assert!(save_card("", background()).unwrap_err().to_string().contains("already exists"), "a new card replaces nothing");
        let mut renamed = background();
        renamed["name"] = json!("yes");
        assert_eq!(save_card("Stream_background.yaml", renamed).unwrap()["card"]["name"], "yes");
        assert_eq!(folder().read("Stream_background.yaml", declared_name).unwrap()["path"], "Stream_background.yaml");
        for path in ["../out.yaml", "a.txt", "folder"] { assert!(save_card(path, background()).is_err(), "{path}"); }

        let content = "# mine\nname: Edited\ncontrols:\n  - {id: go, type: button, macro: m}\n";
        edit_file("sub/edited.yaml", content).unwrap();
        assert_eq!(folder().read("sub/edited.yaml", declared_name).unwrap()["content"], content, "comments stay");
        assert!(edit_file("sub/edited.yaml", "name: x\n").is_err() && edit_file("sub/edited.yaml", "").is_err());
        assert_eq!(folder().read("sub/edited.yaml", declared_name).unwrap()["content"], content, "a broken card is not written");

        assert!(delete_file("sub").is_err(), "folders stay");
        assert!(move_file("sub/edited.yaml", "sub/edited.txt").is_err());
        assert_eq!(move_file("sub/edited.yaml", "moved.json").unwrap()["target"], "moved.json");
        assert_eq!(items().len(), 1, "YAML in a .json file is skipped, the others stay");
        delete_file("moved.json").unwrap();
        delete_file("Stream_background.yaml").unwrap();
        assert!(items().is_empty());
        assert!(delete_file("Stream_background.yaml").is_err());
    }

    #[tokio::test]
    async fn refused_uses_change_nothing() {
        let _serial = SERIAL.lock().await;
        let path = save_card("", background()).unwrap()["path"].as_str().unwrap().to_owned();
        for (file, id, value, reason) in [("nope.yaml", "background", "space", "card not found"), (&path, "nope", "space", "no control"), (&path, "background", "sea", "no option")] {
            let error = run(file, id, &json!(value)).await.unwrap_err().to_string();
            assert!(error.contains(reason), "{error}");
        }
        assert_eq!(variables::cached().get("card_test_background"), None);
        delete_file(&path).unwrap();

        macros::store::insert("card_test_macro".into(), json!({"name": "card_test_macro", "tasks": []}));
        let path = save_card("", json!({"name": "Runs", "controls": [{"id": "go", "type": "slider", "macro": "card_test_macro"}]})).unwrap()["path"].as_str().unwrap().to_owned();
        assert_eq!(run(&path, "go", &json!(5)).await.unwrap(), json!({"value": 5}));
        delete_file(&path).unwrap();
    }
}
