//! The other bots of the streamer and what each of them may do here. Stored in the `bot2bot` section of
//! `integrations.json`, keyed by the instance id the cloud gives a bot.
use crate::{bot2bot::watch::BITRATE_UNSTABLE, config::integrations, macros::js, twitch::events::normalize_config_name};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// Events that never leave this bot: chat is far too frequent for the cloud, the cloud sends Ko-fi events
/// to every bot itself, and all bots of the channel see new chatters and pay rewards on their own. The bots tell
/// each other about their connection and streams themselves.
const LOCAL_EVENTS: &[&str] = &["event_twitch_message", "event_twitch_message_delete", "event_twitch_announcement", "event_currency_reward"];
const LOCAL_EVENT_PREFIXES: &[&str] = &["event_kofi", "event_system_", "event_user_", "event_bot2bot_"];

pub fn is_forwardable(event: &str) -> bool {
    event.starts_with("event_") && !LOCAL_EVENTS.contains(&event) && !LOCAL_EVENT_PREFIXES.iter().any(|prefix| event.starts_with(prefix))
}

/// A bot the cloud listed.
#[derive(Clone, Debug, PartialEq)]
pub struct Peer { pub id: String, pub name: String, pub online: bool }

/// A bot paired on the local network.
#[derive(Clone, Debug, PartialEq)]
pub struct LanPeer {
    pub lan_id: String,
    /// The id of its rules: the one of the cloud when it is registered there too.
    pub id: String,
    pub name: String,
    pub online: bool,
    /// Why it is not online.
    pub problem: String,
}

/// A microphone another bot sends, by its id there.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RemoteMicrophone { pub id: String, pub name: String }

/// Nothing is allowed or forwarded until it is configured.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rules {
    /// Kept to name the bot while the cloud is not connected.
    pub name: String,
    pub allow_alerts: bool,
    pub allowed_macros: Vec<String>,
    pub allowed_events: Vec<String>,
    pub forward_events: Vec<String>,
    /// Sound is accepted unless this is set: a bot only sends what was chosen for this one.
    pub refuse_audio: bool,
    /// The microphones it gets from this bot.
    pub send_microphones: Vec<String>,
    /// The microphones it sent last. Their devices stay while it is offline.
    pub received_microphones: Vec<RemoteMicrophone>,
}

fn names(value: &Value) -> Vec<String> {
    let mut list: Vec<String> = value.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::trim).filter(|name| !name.is_empty()).map(str::to_owned).collect();
    list.sort();
    list.dedup();
    list
}

fn events(value: &Value) -> Vec<String> {
    let mut list = names(value);
    for name in &mut list { *name = normalize_config_name(name); }
    list.retain(|name| is_forwardable(name));
    list
}

impl Rules {
    pub fn from_value(value: &Value) -> Self {
        Rules {
            name: value["name"].as_str().unwrap_or_default().to_owned(),
            allow_alerts: value["allow_alerts"] == true,
            allowed_macros: names(&value["allowed_macros"]),
            allowed_events: events(&value["allowed_events"]),
            forward_events: events(&value["forward_events"]),
            refuse_audio: value["refuse_audio"] == true,
            send_microphones: names(&value["send_microphones"]),
            received_microphones: serde_json::from_value(value["received_microphones"].clone()).unwrap_or_default(),
        }
    }

    pub fn to_value(&self) -> Value {
        json!({"name": self.name, "allow_alerts": self.allow_alerts, "allowed_macros": self.allowed_macros, "allowed_events": self.allowed_events, "forward_events": self.forward_events,
            "refuse_audio": self.refuse_audio, "send_microphones": self.send_microphones, "received_microphones": self.received_microphones})
    }

    /// Why a message of this bot is not run.
    pub fn refusal(&self, kind: &str, payload: &Value) -> Option<String> {
        let listed = |list: &[String], key: &str| payload[key].as_str().is_some_and(|name| list.iter().any(|allowed| allowed == name));
        let allowed = match kind {
            "alert" => self.allow_alerts,
            "macro" => listed(&self.allowed_macros, "macro"),
            "event" => payload["event"] == BITRATE_UNSTABLE || listed(&self.allowed_events, "event"),
            _ => return Some(format!("unknown kind {kind}")),
        };
        let subject = match kind { "alert" => "alerts".to_owned(), _ => format!("{kind} {}", js::to_string(&payload[kind])) };
        (!allowed).then(|| format!("{subject} not allowed"))
    }
}

pub type AllRules = Vec<(String, Rules)>;

pub fn parse_all(section: &Value) -> AllRules {
    section["peers"].as_object().into_iter().flatten().map(|(id, rules)| (id.clone(), Rules::from_value(rules))).collect()
}

/// Changes the stored rules; returns all of them.
pub async fn change(edit: impl FnOnce(&mut Map<String, Value>)) -> anyhow::Result<AllRules> {
    let document = integrations::update(|document| {
        let section = document.entry("bot2bot").or_insert_with(|| json!({}));
        if !section.is_object() { *section = json!({}); }
        let mut peers = section["peers"].as_object().cloned().unwrap_or_default();
        edit(&mut peers);
        section["peers"] = json!(peers);
        true
    }).await?;
    Ok(parse_all(&document["bot2bot"]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_allowed_by_default() {
        let rules = Rules::from_value(&Value::Null);
        assert_eq!(rules, Rules::default());
        for (kind, payload) in [("alert", json!({"message": "hi"})), ("macro", json!({"macro": "a"})), ("event", json!({"event": "event_music_start"})), ("shell", json!({}))] {
            assert!(rules.refusal(kind, &payload).is_some(), "{kind}");
        }
    }

    #[test]
    fn only_listed_names_are_allowed() {
        let rules = Rules::from_value(&json!({"allow_alerts": true, "allowed_macros": ["wave", " wave ", ""], "allowed_events": ["event_music_start"]}));
        assert_eq!(rules.allowed_macros, ["wave"]);
        assert_eq!(rules.refusal("alert", &json!({})), None);
        assert_eq!(rules.refusal("macro", &json!({"macro": "wave"})), None);
        assert_eq!(rules.refusal("event", &json!({"event": "event_music_start"})), None);
        for payload in [json!({"macro": "Wave"}), json!({"macro": "../wave"}), json!({"macro": ["wave"]}), json!({})] {
            assert!(rules.refusal("macro", &payload).is_some(), "{payload}");
        }
        // An event is only another way to run a macro: its own list has to allow it.
        assert!(rules.refusal("macro", &json!({"macro": "event_music_start"})).is_some());
        assert_eq!(Rules::from_value(&rules.to_value()), rules);
    }

    #[test]
    fn some_events_stay_on_this_bot() {
        for event in ["event_twitch_message", "event_kofi", "event_kofi_donation", "event_system_poweroff", "event_user_first_message", "event_currency_reward", "event_bot2bot_connected", "wave"] { assert!(!is_forwardable(event), "{event}"); }
        for event in ["event_twitch_follow", "event_music_start", "event_obs_scene_changed"] { assert!(is_forwardable(event), "{event}"); }
        let rules = Rules::from_value(&json!({"forward_events": ["event_kofi", "event_twitch_follow"]}));
        assert_eq!(rules.forward_events, ["event_twitch_follow"]);
    }
}
