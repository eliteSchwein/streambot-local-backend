//! Events as one thing for MCP clients. For the bot an event is a macro and an asset that are both
//! named like it, with options in either file.
use super::tools::api;
use crate::{events, twitch::events::normalize_config_name};
use serde_json::{json, Map, Value};

/// `(argument and answer, prefix of the file APIs)`
const PARTS: [(&str, &str); 2] = [("macro", "macro"), ("asset", "assets")];

/// The entry of an event the bot knows, also while Twitch is not connected.
async fn known(name: &str) -> Result<Value, String> {
    let name = normalize_config_name(name);
    all().await.into_iter().find(|entry| entry["configName"] == name.as_str()).ok_or_else(|| format!("unknown event: {name:?}, list_events has the names"))
}

async fn all() -> Vec<Value> {
    let registered = events::update_configured_index().await;
    let mut entries: Vec<Value> = registered.into_iter().flat_map(|(_, list)| match list { Value::Array(list) => list, _ => Vec::new() }).collect();
    for entry in events::unregistered_twitch_entries() {
        if !entries.iter().any(|other| other["configName"] == entry["configName"]) { entries.push(events::with_configuration(entry).await); }
    }
    entries
}

/// What a client needs to pick an event; the options only when they are on.
fn summary(entry: &Value) -> Value {
    let mut summary = json!({"event": entry["configName"], "channel": entry["channel"], "macro": entry["macro"], "asset": entry["asset"]});
    for option in ["bypass_interaction_queue", "strip_emotes", "strip_urls"] { if entry[option] == true { summary[option] = json!(true); } }
    if entry["registered"] == false { summary["note"] = json!("fires only while Twitch is connected (some need an affiliate or partner channel)"); }
    summary
}

pub async fn list(channel: &str, configured: Option<bool>) -> Value {
    let events: Vec<Value> = all().await.iter().filter(|entry| (channel.is_empty() || entry["channel"] == channel) && configured.is_none_or(|wanted| entry["configured"] == wanted)).map(summary).collect();
    json!({"events": events})
}

/// The file of one part, `None` when there is none.
async fn file(prefix: &str, name: &str) -> Result<Option<Value>, String> {
    match api(&format!("{prefix}_read"), json!({"path": name})).await {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.ends_with("file not found") => Ok(None),
        Err(error) => Err(error),
    }
}

pub async fn get(event: &str) -> Result<Value, String> {
    let entry = known(event).await?;
    let name = entry["configName"].as_str().unwrap_or_default();
    let mut result = summary(&entry);
    for (part, prefix) in PARTS { result[part] = json!(file(prefix, name).await?); }
    let fields: Map<String, Value> = entry["simulationFields"].as_array().into_iter().flatten().filter_map(|field| Some((field["name"].as_str()?.to_owned(), field["default"].clone()))).collect();
    result["fields"] = Value::Object(fields);
    Ok(result)
}

/// Checks the YAML of one part and gives it the name of the event: only that connects the two.
fn named(content: &str, name: &str) -> Result<String, String> {
    let config: Value = serde_saphyr::from_str(content).map_err(|error| format!("invalid YAML: {error}"))?;
    let Some(config) = config.as_object() else { return Err("the YAML must be a mapping".into()) };
    match config.get("name") {
        None => Ok(format!("name: {name}\n{content}")),
        Some(given) if given == name => Ok(content.to_owned()),
        Some(given) => Err(format!("name must be {name}, not {given}")),
    }
}

pub async fn save(event: &str, arguments: &Map<String, Value>) -> Result<Value, String> {
    let name = known(event).await?["configName"].as_str().unwrap_or_default().to_owned();
    let mut files = Vec::new();
    // Everything is checked before the first file is written.
    for (part, prefix) in PARTS {
        let Some(content) = arguments.get(part).and_then(Value::as_str) else { continue };
        let content = named(content, &name).map_err(|error| format!("{part}: {error}"))?;
        let path = file(prefix, &name).await?.and_then(|file| file["path"].as_str().map(str::to_owned)).unwrap_or_else(|| format!("{name}.yaml"));
        files.push((prefix, path, content));
    }
    if files.is_empty() { return Err("macro or asset is required".into()); }
    for (prefix, path, content) in files { api(&format!("{prefix}_edit"), json!({"path": path, "content": content})).await?; }
    get(&name).await
}

pub async fn delete(event: &str) -> Result<Value, String> {
    let name = known(event).await?["configName"].as_str().unwrap_or_default().to_owned();
    let mut deleted = Vec::new();
    for (_, prefix) in PARTS {
        // The path of a file that was just read, so never a folder.
        let Some(path) = file(prefix, &name).await?.and_then(|file| file["path"].as_str().map(str::to_owned)) else { continue };
        api(&format!("{prefix}_delete"), json!({"path": path})).await?;
        deleted.push(json!({"kind": prefix, "path": path}));
    }
    if deleted.is_empty() { return Err("this event has no macro and no asset".into()); }
    events::update_configured_index().await;
    Ok(json!({"deleted": deleted}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_part_is_named_like_its_event() {
        assert_eq!(named("tasks: []\n", "event_kofi").unwrap(), "name: event_kofi\ntasks: []\n");
        assert_eq!(named("name: event_kofi\ntasks: []", "event_kofi").unwrap(), "name: event_kofi\ntasks: []");
        for wrong in ["name: other\ntasks: []", "- a", "text", "a: [", ""] { assert!(named(wrong, "event_kofi").is_err(), "{wrong:?}"); }
    }

    #[test]
    fn a_summary_is_short() {
        let entry = json!({"configName": "event_kofi", "channel": "kofi", "macro": true, "asset": false, "strip_urls": true, "strip_emotes": false, "simulationFields": [1], "registered": false});
        let summary = summary(&entry);
        assert_eq!((&summary["event"], &summary["strip_urls"], summary.get("strip_emotes"), summary.get("simulationFields")), (&json!("event_kofi"), &json!(true), None, None));
        assert!(summary["note"].is_string());
    }
}
