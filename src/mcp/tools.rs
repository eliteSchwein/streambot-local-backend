//! The MCP tools and which profile each one needs. They run the APIs the panel uses, so an edit
//! through MCP validates, reloads and notifies exactly like one in the panel.
use super::{access, activity, events, tokens::Profile, uploads};
use crate::{audio, internal::{log, runtime, state}, macros::js, obs, server::{apis, registry}};
use rmcp::model::{Tool, ToolAnnotations};
use serde_json::{json, Map, Value};
use std::{path::Path, sync::Arc, time::Duration};

type Arguments = Map<String, Value>;

/// How long a call may take before the client is told that it goes on in the background.
const TIMEOUT: Duration = Duration::from_secs(50);

/// The folders with text files, named like the prefix of their APIs.
const TEXT_KINDS: &[&str] = &["macro", "auto_macro", "commands", "channel_points", "rotating_scene", "dashboard_card", "assets", "overlay"];
/// All folders whose APIs share the operations `list`, `move` and `delete`.
pub const KINDS: &[&str] = &["macro", "auto_macro", "commands", "channel_points", "rotating_scene", "dashboard_card", "assets", "overlay", "media"];
const LISTED_KINDS: &[&str] = &["macro", "auto_macro", "commands", "channel_points", "rotating_scene", "dashboard_card", "assets", "overlay", "media", "music"];

const MUSIC_ACTIONS: &[&str] = &["play", "pause", "toggle_pause", "next", "back", "play_song", "volume", "shuffle", "loop", "loop_file"];
/// `(action, API, parameters it needs)`
const AUDIO_ACTIONS: &[(&str, &str, &[&str])] = &[
    ("volume", "set_volume", &["interface", "volume"]), ("output_volume", "set_audio_output_volume", &["output", "volume"]), ("mute_output", "set_audio_output_mute", &["output", "enabled"]),
    ("link", "link_sink", &["interface", "output"]), ("unlink", "link_sink", &["interface", "output"]), ("link_volume", "set_link_volume", &["interface", "output", "volume"]),
    ("per_link_control", "set_per_link_control", &["interface", "enabled"]), ("apply_preset", "audio_preset_apply", &["preset"]),
];

/// Live state of the panel that is readable: `(name, notification)`. Never `notify_config_update`, it holds the secrets of the `.env`.
const STATES: &[(&str, &str)] = &[
    ("game", "notify_game_update"), ("twitch", "notify_twitch_data"), ("audio", "notify_audio_update"), ("music", "notify_music_update"), ("timer", "notify_timer"),
    ("giveaway", "notify_giveaway_update"), ("interactions", "notify_interaction_queue"), ("rotating_scene", "notify_rotating_scene_runtime_update"),
    ("system", "notify_system_info"), ("updates", "notify_update_manager"),
];

struct Spec {
    name: &'static str,
    profile: Profile,
    /// Whether it can overwrite, delete or trigger something (a hint for the client).
    destructive: bool,
    description: &'static str,
    /// `(name, schema, required)`
    parameters: fn() -> Vec<(&'static str, Value, bool)>,
}

fn string(description: &str) -> Value { json!({"type": "string", "description": description}) }
fn boolean(description: &str) -> Value { json!({"type": "boolean", "description": description}) }
fn number(description: &str) -> Value { json!({"type": "number", "description": description}) }
fn object(description: &str) -> Value { json!({"type": "object", "description": description}) }
fn one_of(values: &[&str], description: &str) -> Value { json!({"type": "string", "enum": values, "description": description}) }
/// The format of a dashboard card (`dashboard_cards`).
fn card() -> Value {
    let text = |description: &str| string(description);
    json!({"type": "object", "description": "The whole card", "additionalProperties": false, "required": ["name", "controls"], "properties": {
        "name": text("Title"), "icon": text("Material Design icon, e.g. mdi-image"),
        "controls": {"type": "array", "minItems": 1, "items": {"type": "object", "additionalProperties": false, "required": ["id", "type"], "properties": {
            "id": text("Unique in the card: letters, digits, _ and -"),
            "type": one_of(&["button", "picker", "switch", "slider", "text", "color", "value"], "button runs a macro, value only shows a variable, the others set a value"),
            "label": text("Shown name"), "icon": text("Material Design icon"), "image": text("Only for button. Picture: path from list_files with the kind media"), "color": text("e.g. #ff8800"),
            "variable": text("Bot variable for the value, without dots. Required for value, not for button; the others need this, a macro or both"),
            "macro": text("Name of the macro to run. Required for button"),
            "options": {"type": "array", "description": "Only for picker", "items": {"type": "object", "additionalProperties": false, "required": ["value"], "properties": {
                "value": text("Stored value"), "label": text("Shown name"), "image": text("Picture: path from list_files with the kind media"), "color": text("e.g. #ff8800")}}},
            "min": number("Only for slider, 0 when missing"), "max": number("Only for slider, 100 when missing"), "step": number("Only for slider")}}}}})
}
fn user() -> (&'static str, Value, bool) { ("id", string("Twitch user id from list_users"), true) }
fn event() -> (&'static str, Value, bool) { ("event", string("Name from list_events, e.g. event_twitch_follow"), true) }
fn currency() -> (&'static str, Value, bool) { ("currency", string("Key of the money system from list_money_systems"), true) }
fn kind(kinds: &[&str]) -> (&'static str, Value, bool) {
    ("kind", one_of(kinds, "Which folder. auto_macro: macros that run on a schedule; dashboard_card: cards of the dashboard, better written with save_dashboard_card; assets: alerts (YAML) that show media; overlay: web pages for OBS; media: images, videos and sounds; music: songs of the player"), true)
}

const TOOLS: &[Spec] = &[
    Spec { name: "get_status", profile: Profile::ReadOnly, destructive: false, description: "Version, startup state and connections (OBS, Twitch, cloud, ...) of the bot.", parameters: Vec::new },
    Spec { name: "get_state", profile: Profile::ReadOnly, destructive: false, description: "Current live state of one area of the bot.",
        parameters: || vec![("area", one_of(&STATES.iter().map(|(name, _)| *name).collect::<Vec<_>>(), "Which area"), true)] },
    Spec { name: "list_files", profile: Profile::ReadOnly, destructive: false, description: "Lists files: macros, auto macros, chat commands, channel point rewards, media, music, ...",
        parameters: || vec![kind(LISTED_KINDS), ("path", string("Subfolder; empty for the top folder"), false)] },
    Spec { name: "read_file", profile: Profile::ReadOnly, destructive: false, description: "Reads one text file. Media and music can only be listed.", parameters: || vec![kind(TEXT_KINDS), ("path", string("Path from list_files"), true)] },
    Spec { name: "list_events", profile: Profile::ReadOnly, destructive: false, description: "The events of the bot (Twitch, OBS, system, Ko-fi, ...) and whether each has a macro and an asset.",
        parameters: || vec![("channel", string("Only this one, e.g. twitch or obs"), false), ("configured", boolean("Only events that do something (true) or nothing (false) yet"), false)] },
    Spec { name: "get_event", profile: Profile::ReadOnly, destructive: false, description: "One event: the macro it runs and the asset (alert) it shows, both as YAML, its options, and the fields it brings with example values. list_template_variables with the context event has all ${...} expressions.", parameters: || vec![event()] },
    Spec { name: "list_template_variables", profile: Profile::ReadOnly, destructive: false, description: "The ${...} expressions a macro can use, with example values.",
        parameters: || vec![("context", one_of(&["auto", "event", "command", "channel_point", "timer", "auto_macro", "macro"], "What runs the macro"), false), ("name", string("Name of the event, command, reward or macro"), false)] },
    Spec { name: "list_variables", profile: Profile::ReadOnly, destructive: false, description: "Names of the stored variables.", parameters: Vec::new },
    Spec { name: "get_variable", profile: Profile::ReadOnly, destructive: false, description: "Value of a stored variable.", parameters: || vec![("key", string("Variable name"), true)] },
    Spec { name: "list_dashboard_cards", profile: Profile::ReadOnly, destructive: false, description: "The dashboard cards the user built: their controls, and the current value of each one that has a variable.", parameters: Vec::new },
    Spec { name: "list_obs_scenes", profile: Profile::ReadOnly, destructive: false, description: "Scenes and sources of every OBS connection.", parameters: Vec::new },

    Spec { name: "list_users", profile: Profile::ReadOnly, destructive: false, description: "Finds viewers the bot knows: messages, last seen and balances. Personal data, use only what the task needs.",
        parameters: || vec![("search", string("Part of a name, or an id"), false), ("sort", one_of(&["last_seen", "messages", "name"], "Order"), false), ("limit", number("1 to 200, default 50"), false), ("offset", number("Skips this many"), false)] },
    Spec { name: "get_user", profile: Profile::ReadOnly, destructive: false, description: "One viewer with notes, assets, balances and the last 50 transactions.", parameters: || vec![user()] },
    Spec { name: "list_money_systems", profile: Profile::ReadOnly, destructive: false, description: "The money systems (channel currencies) with their rules.", parameters: Vec::new },
    Spec { name: "get_leaderboard", profile: Profile::ReadOnly, destructive: false, description: "The richest viewers of a money system.", parameters: || vec![currency(), ("limit", number("Default 10"), false)] },
    Spec { name: "get_audio", profile: Profile::ReadOnly, destructive: false, description: "Audio interfaces with volumes (0 to 1) and links, the outputs and the saved presets.", parameters: Vec::new },
    Spec { name: "get_music", profile: Profile::ReadOnly, destructive: false, description: "What the music player plays, its settings and the song requests. list_files with the kind music lists the songs.", parameters: Vec::new },
    Spec { name: "check_updates", profile: Profile::ReadOnly, destructive: false, description: "Looks for updates of the bot and the system and answers the versions. It can take a minute; get_state updates has the result afterwards. Updates can only be installed by the owner in the admin panel.", parameters: Vec::new },

    Spec { name: "write_file", profile: Profile::Standard, destructive: true, description: "Creates a config file or replaces its whole content. Read the file first when it exists. It is live at once: the bot uses it the next time its event, command, reward or schedule fires.",
        parameters: || vec![kind(TEXT_KINDS), ("path", string("Path with extension, e.g. folder/name.yaml"), true), ("content", string("The complete file (YAML or JSON; HTML, CSS or JS for overlays)"), true)] },
    Spec { name: "move_file", profile: Profile::Standard, destructive: true, description: "Moves or renames a file. Not available for assets.",
        parameters: || vec![kind(KINDS), ("source", string("Current path with extension"), true), ("target", string("New path with extension"), true)] },
    Spec { name: "upload_file", profile: Profile::Standard, destructive: true, description: "Prepares the upload of one media or music file from your machine, replacing a file of that name. Answers a one-time link: send the file there with HTTP PUT, e.g. the `command` it returns. The music player queues a new song at once.",
        parameters: || vec![kind(&["media", "music"]), ("path", string("Path with extension it gets, e.g. folder/image.png (music has no folders)"), true)] },
    Spec { name: "delete_file", profile: Profile::Standard, destructive: true, description: "Deletes one file for good. Folders cannot be deleted.", parameters: || vec![kind(LISTED_KINDS), ("path", string("Path with extension"), true)] },
    Spec { name: "set_variable", profile: Profile::Standard, destructive: true, description: "Sets a stored variable.",
        parameters: || vec![("key", string("Variable name"), true), ("value", json!({"description": "Any JSON value"}), true), ("to_file", boolean("Keep it after a restart"), false)] },
    Spec { name: "delete_variable", profile: Profile::Standard, destructive: true, description: "Deletes a stored variable.",
        parameters: || vec![("key", string("Variable name"), true), ("from_file", boolean("Also delete the saved copy"), false)] },

    Spec { name: "save_dashboard_card", profile: Profile::Standard, destructive: true, description: "Creates a dashboard card, or replaces the one at path. A new card shows up on the dashboard of the admin panel at once; delete_file with the kind dashboard_card removes one. \
        A control with a variable stores its value there: in an overlay, an element with data-controller=\"variable\" and data-variable-key=\"<variable>\" gets it as the attribute data-variable-value, so CSS such as [data-variable-value=\"space\"] can switch a background. A macro is only needed for more; it gets ${value}, ${card} and ${control}.",
        parameters: || vec![("path", string("File from list_dashboard_cards to replace; leave it out for a new card"), false), ("card", card(), true)] },
    Spec { name: "save_event", profile: Profile::Standard, destructive: true, description: "Sets what an event does: the macro it runs, the asset it shows, or both. What is missing stays. Each is the complete YAML, so read it with get_event first; `name` is filled in. Options in either file: bypass_interaction_queue, strip_emotes, strip_urls. Live at once.",
        parameters: || vec![event(), ("macro", string("YAML of the macro, with tasks"), false), ("asset", string("YAML of the asset, e.g. message, sound, video, duration"), false)] },
    Spec { name: "delete_event", profile: Profile::Standard, destructive: true, description: "Deletes the macro and the asset of an event for good, so that it does nothing.", parameters: || vec![event()] },
    Spec { name: "update_user", profile: Profile::Standard, destructive: true, description: "Changes the notes or assets of a viewer; what is missing stays.",
        parameters: || vec![user(), ("notes", string("Replaces the notes"), false), ("assets_enabled", boolean("Whether the assets of the viewer play"), false), ("assets", json!({"type": "array", "items": {"type": "string"}, "description": "Replaces the assets, by name"}), false)] },
    Spec { name: "delete_user", profile: Profile::Standard, destructive: true, description: "Deletes a viewer with all balances for good.", parameters: || vec![user()] },
    Spec { name: "change_balance", profile: Profile::Standard, destructive: true, description: "Adds, removes or sets money of one viewer. It is logged as a transaction.",
        parameters: || vec![user(), currency(), ("method", one_of(&["add", "remove", "set"], "What to do"), true), ("amount", number("Whole number, not negative"), true)] },
    Spec { name: "save_money_system", profile: Profile::Standard, destructive: true, description: "Creates a money system, or changes one when id is given; what is missing stays.",
        parameters: || vec![("id", number("Id from list_money_systems, to change it"), false), ("key", string("a-z, 0-9 and _; needed for a new one"), false), ("name", string("Shown name; needed for a new one"), false),
            ("settings", object("Other fields as list_money_systems shows them, e.g. command, enabled, starting_balance, per_message, rewards"), false)] },

    Spec { name: "run_macro", profile: Profile::FullAccess, destructive: true, description: "Runs a macro now, live on stream, and waits until it has finished.",
        parameters: || vec![("macro", string("Macro name"), true), ("variables", object("Variables for this run"), false)] },
    Spec { name: "use_dashboard_card", profile: Profile::FullAccess, destructive: true, description: "Uses a control of a dashboard card like a click in the panel, live on stream: stores the value and runs its macro.",
        parameters: || vec![("card", string("File from list_dashboard_cards"), true), ("control", string("Id of the control"), true), ("value", json!({"description": "Picker: value of an option; switch: true or false; slider: number; text and color: text; button: nothing"}), false)] },
    Spec { name: "simulate_event", profile: Profile::FullAccess, destructive: true, description: "Fires a configured event as a test, live on stream.",
        parameters: || vec![event(), ("fields", object("Values for the fields get_event shows; the examples are used for the others"), false)] },
    Spec { name: "control_music", profile: Profile::FullAccess, destructive: true, description: "Controls the music player, live on stream.",
        parameters: || vec![("action", one_of(MUSIC_ACTIONS, "What to do"), true), ("song", string("For play_song: name of the song"), false), ("volume", number("For volume: 0 to 100"), false), ("enabled", boolean("For shuffle, loop and loop_file; toggles when missing"), false)] },
    Spec { name: "control_audio", profile: Profile::FullAccess, destructive: true, description: "Changes the audio mix, live on stream. get_audio has the names.",
        parameters: || vec![("action", one_of(&AUDIO_ACTIONS.iter().map(|(action, _, _)| *action).collect::<Vec<_>>(), "What to do"), true), ("interface", string("Audio interface"), false), ("output", string("Audio output"), false),
            ("volume", number("0 to 100"), false), ("enabled", boolean("For mute_output and per_link_control"), false), ("preset", string("For apply_preset"), false)] },
    Spec { name: "save_audio_preset", profile: Profile::FullAccess, destructive: true, description: "Saves the current audio volumes as a preset, replacing one of that name.",
        parameters: || vec![("preset", string("Preset name"), true), ("include_outputs", boolean("Also save which outputs are linked"), false)] },
    Spec { name: "delete_audio_preset", profile: Profile::FullAccess, destructive: true, description: "Deletes an audio preset.", parameters: || vec![("preset", string("Preset name"), true)] },
    Spec { name: "delete_money_system", profile: Profile::FullAccess, destructive: true, description: "Deletes a money system with the balances of every viewer for good.", parameters: || vec![("id", number("Id from list_money_systems"), true)] },
    Spec { name: "obs_request", profile: Profile::FullAccess, destructive: true, description: "Sends any obs-websocket v5 request (e.g. GetSceneList, SetCurrentProgramScene) and answers its response data.",
        parameters: || vec![("request_type", string("obs-websocket request type"), true), ("request_data", object("Request fields"), false), ("connection", string("OBS connection, `default` when missing"), false)] },
    Spec { name: "list_apis", profile: Profile::ReadOnly, destructive: false, description: "The bot APIs this token can use with call_api, for everything without its own tool: categories, styles, timers, Twitch moderation, ...", parameters: Vec::new },
    Spec { name: "call_api", profile: Profile::ReadOnly, destructive: true, description: "Calls a bot API of the admin panel. Which ones depends on the profile of the token, see list_apis. Prefer the other tools where one fits.",
        parameters: || vec![("method", string("Name from list_apis"), true), ("params", object("Parameters of the API"), false)] },
];

impl Spec {
    /// The profile a call needs that touches files of `kind`.
    fn required(&self, kind: Option<&str>) -> Profile {
        match kind { Some(kind) if self.profile > Profile::ReadOnly => self.profile.max(access::file_changes(kind)), _ => self.profile }
    }

    fn tool(&self, profile: Profile) -> Tool {
        let mut parameters = (self.parameters)();
        // Only the folders this profile can use.
        for (_, schema, _) in parameters.iter_mut().filter(|(name, _, _)| *name == "kind") {
            if let Some(kinds) = schema["enum"].as_array_mut() { kinds.retain(|kind| self.required(kind.as_str()) <= profile); }
        }
        let required: Vec<&str> = parameters.iter().filter(|(_, _, required)| *required).map(|(name, _, _)| *name).collect();
        let properties: Arguments = parameters.iter().map(|(name, schema, _)| ((*name).to_owned(), schema.clone())).collect();
        let mut schema = Map::new();
        schema.insert("type".into(), json!("object"));
        schema.insert("properties".into(), Value::Object(properties));
        schema.insert("required".into(), json!(required));
        schema.insert("additionalProperties".into(), json!(false));
        // With a read only token even `call_api` can only read.
        let destructive = self.destructive && profile > Profile::ReadOnly;
        let annotations = ToolAnnotations::new().read_only(!destructive).destructive(destructive);
        Tool::new(self.name, self.description, Arc::new(schema)).with_annotations(annotations)
    }
}

/// The tools a profile can see and call.
pub fn available(profile: Profile) -> Vec<Tool> { TOOLS.iter().filter(|spec| spec.profile <= profile).map(|spec| spec.tool(profile)).collect() }

/// Runs a tool for a token. The work happens on the main runtime and goes on when the client
/// disconnects, so nothing stops halfway.
pub async fn call(token: &str, profile: Profile, name: &str, arguments: Arguments) -> Result<Value, String> {
    let Some(spec) = TOOLS.iter().find(|spec| spec.name == name) else { return Err(format!("unknown tool: {name:?}")) };
    let kind = arguments.get("kind").and_then(Value::as_str);
    if spec.required(kind) > profile {
        log::warn(&format!("mcp: {token} may not use {name}{}", subject(&arguments)));
        let what = if spec.profile <= profile { format!("{name} for {}", kind.unwrap_or_default()) } else { name.to_owned() };
        return Err(format!("the profile of this token does not allow {what}"));
    }
    check(spec, &arguments)?;
    if name != "get_status" && !state::is_ready() { return Err("the bot is still starting, try again in a moment".into()); }
    log::regular(&format!("mcp: {token} uses {name}{}", subject(&arguments)));
    // Only prepares the upload, which is shown when it comes in.
    if name == "upload_file" {
        let text = |key: &str| arguments.get(key).and_then(Value::as_str).unwrap_or_default();
        return uploads::prepare(token, text("kind"), &file_path(text("kind"), text("path")).await?);
    }
    let id = activity::begin(token, spec.name, spec.destructive, &arguments);
    let work = runtime::spawn(async move {
        let result = run(spec.name, profile, arguments).await;
        activity::finish(id, &result);
        result
    });
    match tokio::time::timeout(TIMEOUT, work).await {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => {
            let result = Err(format!("{name} failed: {error}"));
            activity::finish(id, &result);
            result
        }
        Err(_) => Ok(json!({"status": "still running in the background"})),
    }
}

/// What a call is about, for the log. Never contents or values. Quoted, so it cannot forge log lines.
fn subject(arguments: &Arguments) -> String {
    ["area", "kind", "event", "path", "source", "target", "key", "macro", "control", "request_type", "method", "action"].iter()
        .filter_map(|key| arguments.get(*key).and_then(Value::as_str)).map(|value| format!(" {value:?}")).collect()
}

/// Checks the arguments against the schema of the tool.
fn check(spec: &Spec, arguments: &Arguments) -> Result<(), String> {
    let parameters = (spec.parameters)();
    if let Some(unknown) = arguments.keys().find(|key| !parameters.iter().any(|(name, _, _)| name == key)) { return Err(format!("unknown argument: {unknown:?}")); }
    for (name, schema, required) in parameters {
        let Some(value) = arguments.get(name) else {
            if required { return Err(format!("{name} is required")); }
            continue;
        };
        let matches = match schema["type"].as_str() { Some("string") => value.is_string(), Some("boolean") => value.is_boolean(), Some("object") => value.is_object(), Some("number") => value.is_number(), Some("array") => value.is_array(), _ => true };
        if !matches { return Err(format!("{name} must be a {}", schema["type"].as_str().unwrap_or_default())); }
        if schema["enum"].as_array().is_some_and(|allowed| !allowed.contains(value)) { return Err(format!("{name} must be one of {}", schema["enum"])); }
    }
    Ok(())
}

/// A path that names something below the config folder. The delete APIs would take `.` as the whole folder.
fn inner_path(path: &str) -> Result<String, String> {
    let parts: Vec<&str> = path.split(['/', '\\']).map(str::trim).filter(|part| !part.is_empty() && *part != ".").collect();
    if parts.is_empty() || parts.contains(&"..") { return Err("path must name a file inside the folder".into()); }
    Ok(parts.join("/"))
}

/// An `inner_path` of a file: the APIs delete and move whole folders otherwise.
async fn file_path(kind: &str, path: &str) -> Result<String, String> {
    let path = inner_path(path)?;
    let extension = Path::new(&path).extension().and_then(|extension| extension.to_str()).unwrap_or_default().to_lowercase();
    match kind {
        "overlay" => return any_file(&crate::overlay::files::root(), path).await,
        "media" => return any_file(&crate::media::assets_root(), path).await,
        "music" if path.contains('/') => return Err("music has no folders".into()),
        "music" => return Ok(path),
        _ => {}
    }
    if ["yaml", "yml", "json"].contains(&extension.as_str()) { Ok(path) } else { Err("path must be a .yaml, .yml or .json file".into()) }
}

/// Overlay and media files have any extension, and a folder can look like one (`v1.2`).
async fn any_file(root: &Path, path: String) -> Result<String, String> {
    if Path::new(&path).extension().is_none() { return Err("path must be a file with an extension".into()); }
    if tokio::fs::metadata(root.join(&path)).await.is_ok_and(|metadata| metadata.is_dir()) { return Err("folders cannot be changed".into()); }
    Ok(path)
}

pub async fn api(method: &str, params: Value) -> Result<Value, String> {
    let api = apis::websocket(method).ok_or_else(|| format!("not available: {method}"))?;
    let result = api.handle(params).await;
    match result.get("error").filter(|error| js::truthy(error)) {
        Some(Value::Bool(_)) => Err(result["message"].as_str().unwrap_or("the bot refused this").to_owned()),
        Some(error) => Err(js::to_string(error)),
        None if result["status"] == "error" => Err(result["message"].as_str().unwrap_or("this did not work").to_owned()),
        None if result.is_null() => Ok(json!({"status": "okay"})),
        None => Ok(result),
    }
}

/// The arguments with other names, as an API wants them. Missing ones stay missing.
fn pick(arguments: &Arguments, names: &[(&str, &str)]) -> Value {
    Value::Object(names.iter().filter_map(|(from, to)| Some(((*to).to_owned(), arguments.get(*from)?.clone()))).collect())
}

async fn control_audio(arguments: &Arguments) -> Result<Value, String> {
    let action = arguments["action"].as_str().unwrap_or_default();
    let (_, method, needs) = AUDIO_ACTIONS.iter().find(|(name, _, _)| *name == action).ok_or("unknown action")?;
    if let Some(missing) = needs.iter().find(|key| !arguments.contains_key(**key)) { return Err(format!("{missing} is required for {action}")); }
    // Setting the volume of an unknown interface answers nothing.
    if let Some(interface) = arguments.get("interface").and_then(Value::as_str).filter(|interface| audio::data().get(*interface).is_none()) { return Err(format!("unknown audio interface: {interface:?}")); }
    let mut params = pick(arguments, &[("interface", "interface"), ("output", "output"), ("volume", "volume"), ("enabled", if action == "mute_output" { "muted" } else { "enabled" }), ("preset", "name")]);
    if let Some(volume) = params["volume"].as_f64() { params["volume"] = json!(volume.clamp(0.0, 100.0) / 100.0); }
    if action == "unlink" { params["unlink"] = json!(true); }
    api(method, params).await
}

async fn run(name: &'static str, profile: Profile, arguments: Arguments) -> Result<Value, String> {
    let text = |key: &str| arguments.get(key).and_then(Value::as_str).unwrap_or_default();
    let value = |key: &str| arguments.get(key).cloned().unwrap_or(Value::Null);
    let flag = |key: &str| arguments.get(key).and_then(Value::as_bool).unwrap_or(false);
    let file_api = |operation: &str| format!("{}_{operation}", text("kind"));
    match name {
        "get_status" => Ok(json!({"version": crate::VERSION, "status": crate::status(), "connections": crate::connection::all()})),
        "get_state" => {
            let method = STATES.iter().find(|(area, _)| *area == text("area")).map(|(_, method)| *method).ok_or("unknown area")?;
            Ok(registry::get().snapshot(method).unwrap_or(Value::Null))
        }
        "list_files" if text("kind") == "music" => api("music_playlist", json!({"show_all": true})).await,
        "list_files" => api(&file_api("list"), json!({"path": text("path")})).await,
        "read_file" => api(&file_api("read"), json!({"path": inner_path(text("path"))?})).await,
        "list_events" => Ok(events::list(text("channel"), arguments.get("configured").and_then(Value::as_bool)).await),
        "get_event" => events::get(text("event")).await,
        "list_template_variables" => api("macro_template_variables", json!({"context": arguments.get("context").cloned().unwrap_or(json!("auto")), "name": text("name")})).await,
        "list_variables" => api("variables_list", json!({})).await,
        "get_variable" => api("variables_get", json!({"key": text("key")})).await,
        "list_dashboard_cards" => api("dashboard_card_cards", json!({})).await,
        "list_obs_scenes" => Ok(obs::all_scene_data()),
        "list_users" => api("users_list", Value::Object(arguments)).await,
        "get_user" => api("users_get", json!({"id": text("id")})).await,
        "list_money_systems" => api("currencies_list", json!({})).await,
        "get_leaderboard" => api("currencies_top", Value::Object(arguments)).await,
        "get_audio" => Ok(json!({"interfaces": audio::data(), "outputs": audio::outputs(), "presets": audio::presets()})),
        "get_music" => Ok(json!({"player": api("music_status", json!({})).await?, "song_requests": api("music_song_requests", json!({})).await?})),
        "check_updates" => api("update_refresh", json!({})).await,

        "write_file" => api(&file_api("edit"), json!({"path": file_path(text("kind"), text("path")).await?, "content": text("content")})).await,
        "move_file" => api(&file_api("move"), json!({"source": file_path(text("kind"), text("source")).await?, "target": file_path(text("kind"), text("target")).await?})).await,
        "delete_file" if text("kind") == "music" => {
            let name = file_path("music", text("path")).await?;
            api("music_playlist_delete", json!({"filename": name})).await.map(|_| json!({"path": name}))
        }
        "delete_file" => api(&file_api("delete"), json!({"path": file_path(text("kind"), text("path")).await?})).await,
        "set_variable" => api("variables_set", json!({"key": text("key"), "value": value("value"), "to_file": flag("to_file")})).await,
        "delete_variable" => api("variables_delete", json!({"key": text("key"), "from_file": flag("from_file")})).await,

        "save_dashboard_card" => {
            let path = if text("path").is_empty() { String::new() } else { file_path("dashboard_card", text("path")).await? };
            api("dashboard_card_save", json!({"path": path, "card": value("card")})).await
        }
        "save_event" => events::save(text("event"), &arguments).await,
        "delete_event" => events::delete(text("event")).await,
        "update_user" => api("users_update", Value::Object(arguments)).await,
        "delete_user" => api("users_delete", json!({"id": text("id")})).await,
        "change_balance" => api("users_balance", Value::Object(arguments)).await,
        "save_money_system" => {
            let mut currency = arguments.get("settings").and_then(Value::as_object).cloned().unwrap_or_default();
            // Only the argument decides which one is changed.
            currency.remove("id");
            currency.extend(arguments.into_iter().filter(|(key, _)| key != "settings"));
            api("currencies_save", Value::Object(currency)).await
        }
        "save_audio_preset" => api("audio_preset_save", json!({"name": text("preset"), "include_volumes": true, "include_outputs": flag("include_outputs")})).await,
        "delete_audio_preset" => api("audio_preset_delete", json!({"name": text("preset")})).await,

        "control_audio" => control_audio(&arguments).await,
        "delete_money_system" => api("currencies_delete", json!({"id": value("id")})).await,
        "run_macro" => api("trigger_macro", json!({"macro": text("macro"), "variables": arguments.get("variables").cloned().unwrap_or(json!({}))})).await,
        "use_dashboard_card" => api("dashboard_card_run", json!({"card": text("card"), "control": text("control"), "value": value("value")})).await,
        "simulate_event" => api("events_simulate", json!({"configName": text("event"), "event": arguments.get("fields").cloned().unwrap_or(json!({}))})).await,
        "control_music" => {
            let action = text("action");
            for (needs, key) in [("play_song", "song"), ("volume", "volume")] { if action == needs && !arguments.contains_key(key) { return Err(format!("{key} is required for {action}")); } }
            let params: Arguments = arguments.iter().filter(|(key, _)| *key != "action").map(|(key, value)| (key.clone(), value.clone())).collect();
            api(&format!("music_{action}"), Value::Object(params)).await
        }
        "obs_request" => {
            let connection = Some(text("connection")).filter(|name| !name.is_empty()).unwrap_or("default");
            // `obs::send` only logs a missing connection.
            if !obs::connected_names().iter().any(|name| name == connection) { return Err(format!("OBS {connection:?} is not connected")); }
            obs::send(text("request_type"), arguments.get("request_data").cloned(), connection).await.map_err(|error| error.to_string())
        }
        "list_apis" => Ok(access::list(profile)),
        "call_api" => {
            access::check(profile, text("method"))?;
            api(text("method"), arguments.get("params").cloned().unwrap_or(json!({}))).await
        }
        _ => Err(format!("unknown tool: {name}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(profile: Profile) -> Vec<String> { available(profile).iter().map(|tool| tool.name.to_string()).collect() }
    fn arguments(value: Value) -> Arguments { value.as_object().unwrap().clone() }

    #[test]
    fn profiles_see_only_their_tools() {
        let (read, standard, full) = (names(Profile::ReadOnly), names(Profile::Standard), names(Profile::FullAccess));
        assert!(available(Profile::ReadOnly).iter().all(|tool| tool.annotations.as_ref().unwrap().read_only_hint == Some(true)));
        for tool in ["write_file", "move_file", "upload_file", "delete_file", "set_variable", "delete_variable", "save_dashboard_card", "save_event", "delete_event", "update_user", "delete_user", "change_balance", "save_money_system"] { assert!(!read.contains(&tool.to_owned()) && standard.contains(&tool.to_owned())); }
        for tool in ["run_macro", "use_dashboard_card", "simulate_event", "control_music", "control_audio", "save_audio_preset", "delete_audio_preset", "delete_money_system", "obs_request"] { assert!(!standard.contains(&tool.to_owned()) && full.contains(&tool.to_owned())); }
        assert_eq!(full.len(), TOOLS.len());
    }

    #[test]
    fn standard_can_only_list_music() {
        let has_music = |profile: Profile, name: &str| {
            let tool = available(profile).into_iter().find(|tool| tool.name == name).unwrap();
            tool.input_schema["properties"]["kind"]["enum"].as_array().unwrap().contains(&json!("music"))
        };
        assert!(has_music(Profile::ReadOnly, "list_files") && has_music(Profile::Standard, "list_files"));
        for tool in ["upload_file", "delete_file"] { assert!(!has_music(Profile::Standard, tool) && has_music(Profile::FullAccess, tool), "{tool}"); }
    }

    #[tokio::test]
    async fn calls_above_the_profile_are_refused() {
        for (profile, tool, input) in [(Profile::ReadOnly, "delete_file", json!({"kind": "macro", "path": "a.yaml"})), (Profile::Standard, "run_macro", json!({"macro": "a"})), (Profile::Standard, "delete_money_system", json!({"id": 1})),
            (Profile::Standard, "upload_file", json!({"kind": "music", "path": "a.mp3"})), (Profile::Standard, "delete_file", json!({"kind": "music", "path": "a.mp3"})), (Profile::Standard, "save_audio_preset", json!({"preset": "a"}))] {
            assert!(call("t", profile, tool, arguments(input)).await.unwrap_err().contains("does not allow"));
        }
        assert!(call("t", Profile::FullAccess, "nope", Arguments::new()).await.unwrap_err().contains("unknown tool"));
        for (profile, method) in [(Profile::ReadOnly, "users_update"), (Profile::Standard, "trigger_macro"), (Profile::Standard, "macro_delete"), (Profile::FullAccess, "update_all"), (Profile::FullAccess, "mcp_token_create")] {
            assert!(run("call_api", profile, arguments(json!({"method": method}))).await.is_err(), "{method}");
        }
        assert!(control_audio(&arguments(json!({"action": "volume", "volume": 5}))).await.unwrap_err().contains("interface is required"));
        assert!(call("t", Profile::ReadOnly, "upload_file", arguments(json!({"kind": "media", "path": "a.png"}))).await.unwrap_err().contains("does not allow"));
    }

    #[test]
    fn arguments_follow_the_schema() {
        let spec = |name: &str| TOOLS.iter().find(|spec| spec.name == name).unwrap();
        assert!(check(spec("read_file"), &arguments(json!({"kind": "macro", "path": "a.yaml"}))).is_ok());
        for wrong in [json!({"kind": "macro"}), json!({"kind": "integrations", "path": "a"}), json!({"kind": "macro", "path": 5}), json!({"kind": "macro", "path": "a", "extra": 1})] {
            assert!(check(spec("read_file"), &arguments(wrong.clone())).is_err(), "{wrong}");
        }
        assert!(check(spec("set_variable"), &arguments(json!({"key": "a", "value": null}))).is_ok());
    }

    #[tokio::test]
    async fn paths_name_a_file_inside_the_folder() {
        for path in ["", ".", "/", "./", "a/..", "../a.yaml", "a/../../b.yaml", "..\\b.yaml", " . "] { assert!(inner_path(path).is_err(), "{path:?}"); }
        assert_eq!(inner_path("/a/./b.yaml").unwrap(), "a/b.yaml");
        for path in ["folder", "a.sh", "a/b"] { assert!(file_path("macro", path).await.is_err(), "{path}"); }
        for (kind, path) in [("media", "folder"), ("media", "../a.png"), ("music", "a/b.mp3")] { assert!(file_path(kind, path).await.is_err(), "{path}"); }
        assert_eq!(file_path("music", "b.mp3").await.unwrap(), "b.mp3");
        assert_eq!(file_path("macro", "a/B.YAML").await.unwrap(), "a/B.YAML");
    }

    #[tokio::test]
    async fn an_overlay_folder_is_not_a_file() {
        let root = std::env::temp_dir().join(format!("streambot-mcp-overlay-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("v1.2")).unwrap();
        for path in ["v1.2", "folder"] { assert!(any_file(&root, path.into()).await.is_err(), "{path}"); }
        assert_eq!(any_file(&root, "v1.2/new.html".into()).await.unwrap(), "v1.2/new.html");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_log_names_no_values() {
        assert_eq!(subject(&arguments(json!({"key": "a\nb", "value": "secret", "content": "secret"}))), " \"a\\nb\"");
    }
}
