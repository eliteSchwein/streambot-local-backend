//! What other bots of the streamer are at the sound server: an output per bot (what is linked to it is sent, see
//! `bot2bot::audio`), an interface with the sound of a bot, and a recording device per microphone of a bot.
use super::{audio, init_interface, linked_outputs_of, notify_update, pulse, save_volumes, schedule_update, set_linked, sink};
use crate::internal::log;
use serde_json::{json, Map, Value};
use std::sync::{Mutex, MutexGuard};

const OUTPUT: &str = "streambot_to_";
const MICROPHONE_SINK: &str = "streambot_mic_";
const MICROPHONE: &str = "streambot_microphone_";
const INTERFACE: &str = "bot_";

#[derive(Clone, Debug, PartialEq)]
pub enum Device {
    Output { bot: String, name: String },
    Microphone { bot: String, id: String, name: String },
}

/// Part of a name at the sound server.
fn short(id: &str) -> String { id.chars().filter(char::is_ascii_alphanumeric).take(12).collect::<String>().to_lowercase() }

pub fn output_sink(bot: &str) -> String { format!("{OUTPUT}{}", short(bot)) }
pub fn interface(bot: &str) -> String { format!("{INTERFACE}{}", short(bot)) }
pub fn microphone_sink(bot: &str, id: &str) -> String { format!("{MICROPHONE_SINK}{}_{}", short(bot), short(id)) }
pub fn is_from_bot(source: &str) -> bool { source.starts_with(MICROPHONE) }

/// Quotes and the like would end the value in the arguments of the module. The value itself needs both kinds of quotes
/// around it, otherwise it ends at the first space.
fn label(name: &str) -> String { name.chars().filter(|ch| !ch.is_control() && !['"', '\'', '\\'].contains(ch)).collect::<String>().trim().to_owned() }

impl Device {
    /// The modules it consists of: the name each one gets and its arguments.
    fn modules(&self) -> Vec<(String, Vec<String>)> {
        let null_sink = |sink: String, channels: u8, label: &str| {
            let properties = format!("sink_properties=\"device.description='{label}' node.description='{label}' node.nick='{label}' node.virtual=true node.hidden=true device.api=virtual media.class=Audio/Sink\"");
            (sink.clone(), vec!["module-null-sink".to_owned(), format!("sink_name={sink}"), "rate=48000".into(), format!("channels={channels}"), properties])
        };
        match self {
            Self::Output { bot, name } => vec![null_sink(output_sink(bot), 2, &label(name))],
            Self::Microphone { bot, id, name } => {
                let (sink, source) = (microphone_sink(bot, id), format!("{MICROPHONE}{}_{}", short(bot), short(id)));
                // A monitor is no microphone for most programs, a source made from it is.
                let microphone = vec!["module-remap-source".to_owned(), format!("master={sink}.monitor"), format!("source_name={source}"), "channels=1".into(), "master_channel_map=mono".into(), "channel_map=mono".into(),
                    format!("source_properties=\"device.description='{0}' node.description='{0}' node.nick='{0}'\"", label(name))];
                vec![null_sink(sink, 1, &label(name)), (source, microphone)]
            }
        }
    }
}

static OUTPUTS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

fn outputs() -> MutexGuard<'static, Vec<(String, String)>> { OUTPUTS.lock().unwrap_or_else(|error| error.into_inner()) }

/// The bot behind an output.
pub fn output_name(sink: &str) -> Option<String> { outputs().iter().find(|(known, _)| known == sink).map(|(_, name)| name.clone()) }

fn module_name(line: &str) -> Option<&str> {
    let name = line.split_whitespace().find_map(|part| part.strip_prefix("sink_name=").or_else(|| part.strip_prefix("source_name=")))?.trim_matches(['"', '\'']);
    [OUTPUT, MICROPHONE_SINK, MICROPHONE].iter().any(|prefix| name.starts_with(prefix)).then_some(name)
}

/// Creates the missing devices and removes those of bots that are gone.
pub async fn sync(devices: &[Device]) -> Result<(), String> {
    static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one = ONE.lock().await;
    let named: Vec<(String, String)> = devices.iter().filter_map(|device| match device { Device::Output { bot, name } => Some((output_sink(bot), name.clone())), Device::Microphone { .. } => None }).collect();
    let renamed = std::mem::replace(&mut *outputs(), named.clone()) != named;

    let wanted: Vec<(String, Vec<String>)> = devices.iter().flat_map(Device::modules).collect();
    let listed = pulse::run(&["list", "modules", "short"]).await?;
    let existing: Vec<(&str, &str)> = listed.lines().filter_map(|line| Some((line.split_whitespace().next()?, module_name(line)?))).collect();
    let mut changed = renamed;
    // The last one first: a microphone is removed before the sink it listens to.
    for (id, name) in existing.iter().rev().filter(|(_, name)| !wanted.iter().any(|(wanted, _)| wanted == name)) {
        if let Err(error) = pulse::run(&["unload-module", id]).await { log::warn(&format!("removing the audio device {name} failed: {error}")); }
        changed = true;
    }
    let mut result = Ok(());
    for (name, module) in wanted.iter().filter(|(name, _)| !existing.iter().any(|(_, known)| known == name)) {
        let arguments: Vec<String> = std::iter::once("load-module".to_owned()).chain(module.iter().cloned()).collect();
        match pulse::run_owned(&arguments).await { Ok(_) => changed = true, Err(error) => result = Err(format!("creating the audio device {name} failed: {error}")) }
    }
    if changed { schedule_update(true); }
    result
}

/// Ends the links to outputs of bots that are not paired any more.
pub async fn unlink_gone(bots: &[String]) {
    let kept: Vec<String> = bots.iter().map(|bot| output_sink(bot)).collect();
    let is_gone = |output: &String| output.starts_with(OUTPUT) && !kept.contains(output);
    let changed: Vec<(String, Vec<String>)> = {
        let mut audio = audio();
        audio.data.iter_mut().filter_map(|(key, state)| {
            let linked = linked_outputs_of(state);
            if !linked.iter().any(is_gone) { return None; }
            let left: Vec<String> = linked.into_iter().filter(|output| !is_gone(output)).collect();
            set_linked(state, &left);
            Some((key.clone(), left))
        }).collect()
    };
    if changed.is_empty() { return; }
    for (key, linked) in &changed { sink::setup(key, linked, false).await; }
    save_volumes();
    notify_update();
}

// --- the sound of a bot as an interface -------------------------------------------------------------

/// Its settings. The sender has set its volumes already, so it starts at 100 %.
fn settings(name: &str) -> Value { json!({"default_volume": 1, "min_range": 0, "max_range": 1, "steps_range": 0.01, "pipewire_sink": true, "remote_bot": name}) }

/// The bots that have sent sound before, with their saved volumes and outputs.
pub(super) fn saved_interfaces(saved: &Value) -> Map<String, Value> {
    saved.as_object().into_iter().flatten().filter(|(key, _)| key.starts_with(INTERFACE)).filter_map(|(key, state)| Some((key.clone(), settings(state["remote_bot"].as_str()?)))).collect()
}

/// The interface for the sound of a bot. A new one plays on the default output.
pub async fn add_interface(bot: &str, name: &str) {
    let key = interface(bot);
    {
        let mut audio = audio();
        if let Some(state) = audio.data.get_mut(&key) {
            if state["remote_bot"] == name { return; }
            state["remote_bot"] = json!(name);
        }
    }
    if !audio().data.contains_key(&key) {
        let default_output = pulse::default_sink_name().await;
        init_interface(&key, &settings(name), &Value::Null, default_output.as_deref()).await;
        log::notice(&format!("the sound of {name} is on the audio page now"));
    }
    save_volumes();
    schedule_update(true);
}

pub async fn remove_gone_interfaces(bots: &[String]) {
    let kept: Vec<String> = bots.iter().map(|bot| interface(bot)).collect();
    let gone: Vec<String> = audio().data.iter().filter(|(key, state)| state["remote_bot"].is_string() && !kept.contains(key)).map(|(key, _)| key.clone()).collect();
    for key in &gone {
        sink::remove(key).await;
        audio().data.shift_remove(key);
    }
    if !gone.is_empty() { save_volumes(); schedule_update(true); }
}

/// Sound of a bot is never sent to a bot: two that send each other everything would be a loop.
pub fn is_loop(state: &Value, output: &str) -> bool { state["remote_bot"].is_string() && output.starts_with(OUTPUT) }

/// Whether anything is linked to the output of a bot.
pub fn is_output_used(bot: &str) -> bool {
    let sink = output_sink(bot);
    audio().data.values().any(|state| !is_loop(state, &sink) && linked_outputs_of(state).contains(&sink))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::test_support::{FakePactl, SERIAL};

    fn microphone(id: &str) -> Device { Device::Microphone { bot: "bot-1".into(), id: id.into(), name: "Desk \"1\"".into() } }

    #[tokio::test]
    async fn devices_follow_the_paired_bots() {
        let _serial = SERIAL.lock().await;
        let fake = FakePactl::install();
        let output = Device::Output { bot: "bot-1".into(), name: "PC".into() };
        sync(&[output.clone(), microphone("a"), microphone("b")]).await.unwrap();
        assert_eq!((fake.module_count("module-null-sink"), fake.module_count("module-remap-source")), (3, 2));
        assert_eq!(fake.module_count("source_name=streambot_microphone_bot1_a channels=1 master_channel_map=mono channel_map=mono source_properties=\"device.description='Desk 1' "), 1);
        assert_eq!(output_name("streambot_to_bot1").as_deref(), Some("PC"));

        let before = fake.calls().len();
        sync(&[output.clone(), microphone("a"), microphone("b")]).await.unwrap();
        assert!(!fake.calls()[before..].iter().any(|call| call.contains("load-module")), "what exists stays");

        sync(&[microphone("b")]).await.unwrap();
        assert_eq!((fake.module_count("streambot_to_"), fake.module_count("bot1_a"), fake.module_count("bot1_b")), (0, 0, 2));
        assert_eq!(output_name("streambot_to_bot1"), None);
        sync(&[]).await.unwrap();
        fake.uninstall();
    }

    #[test]
    fn only_interfaces_of_bots_are_restored_and_they_never_go_back() {
        let saved = json!({"music": {"current_volume": 1}, "bot_abc": {"remote_bot": "PC", "current_volume": 0.5}, "bot_mine": {"current_volume": 1}});
        let restored = saved_interfaces(&saved);
        assert_eq!((restored.len(), &restored["bot_abc"]["remote_bot"]), (1, &json!("PC")));
        assert!(is_loop(&restored["bot_abc"], &output_sink("x")) && !is_loop(&restored["bot_abc"], "alsa") && !is_loop(&json!({}), &output_sink("x")));
    }
}
