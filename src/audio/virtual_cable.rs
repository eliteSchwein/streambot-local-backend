//! The pure side of the virtual audio cables (TS VirtualAudioCableHelper): ids, sink names and the
//! configured cables. The cable runtime (sinks + the WebRTC publisher) lives in `cable_runtime`.
use crate::config::settings;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub struct Cable {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    /// Audio interfaces routed to this cable; `None` when the setting has no `channels`.
    pub channels: Option<Vec<String>>,
}

pub fn sanitize_id(value: &str) -> String {
    let lowered = value.trim().to_lowercase();
    let mut result = String::new();
    let mut pending_dash = false;
    for character in lowered.chars() {
        if character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_' || character == '-' {
            if pending_dash && !result.is_empty() { result.push('-'); }
            pending_dash = false;
            result.push(character);
        } else { pending_dash = true; }
    }
    let trimmed = result.trim_matches('-').to_owned();
    if trimmed.is_empty() { "cable".to_owned() } else { trimmed }
}

/// TS `getVirtualAudioCableSinkName`.
pub fn sink_name(id: &str) -> String { format!("streambot_virtual_{}", sanitize_id(id)) }

/// Reads the cables from a `virtual_audio_cables` setting.
pub fn parse(value: &Value) -> Vec<Cable> {
    value.as_array().map(|list| list.iter().filter_map(|item| {
        let id = item["id"].as_str()?.to_owned();
        Some(Cable {
            name: item["name"].as_str().filter(|name| !name.trim().is_empty()).unwrap_or(&id).to_owned(),
            enabled: item["enabled"].as_bool().unwrap_or(true),
            channels: item["channels"].as_array().map(|channels| channels.iter().filter_map(|c| c.as_str().map(str::to_owned)).collect()),
            id,
        })
    }).collect()).unwrap_or_default()
}

/// TS `getVirtualAudioCableSettings`.
pub fn cables() -> Vec<Cable> { parse(&settings::section("virtual_audio_cables")) }

/// TS `isVirtualAudioCableSink`: an enabled cable owns the sink.
pub fn is_sink(name: &str) -> bool {
    let name = name.trim();
    cables().iter().any(|cable| cable.enabled && sink_name(&cable.id) == name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ids_become_sink_names() {
        assert_eq!(sanitize_id("  My Cable!! 1 "), "my-cable-1");
        assert_eq!(sanitize_id("???"), "cable");
        assert_eq!(sink_name("Overlay"), "streambot_virtual_overlay");
    }

    #[test]
    fn cables_are_read_from_the_setting() {
        let cables = parse(&json!([{"id": "overlay", "name": "Overlay", "enabled": false, "channels": ["alert"]}, {"id": "b"}, "junk"]));
        assert_eq!(cables.len(), 2);
        assert_eq!((cables[0].enabled, cables[0].channels.clone()), (false, Some(vec!["alert".to_owned()])));
        assert_eq!((cables[1].name.as_str(), cables[1].enabled, cables[1].channels.clone()), ("b", true, None));
    }
}
