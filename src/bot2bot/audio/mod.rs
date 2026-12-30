//! Sound between paired bots, directly over the local network. The audio page has an output for every paired bot: what is
//! linked to it is sent and is an own interface on the other side. Chosen microphones are sent as well and are recording
//! devices there, for OBS or a camera.
mod playout;
mod receive;
mod send;
pub mod wire;

use super::{peers::{RemoteMicrophone, Rules}, state};
use crate::{audio::bots::{self, Device}, internal::{log, runtime}, webcam::microphones};
use send::Sender;
use serde::Serialize;
use serde_json::{json, Value};
use std::{collections::HashMap, sync::{LazyLock, Mutex, MutexGuard}, time::Duration};
use tokio::sync::Notify;
use wire::Source;

pub use receive::routes;

/// Devices that somebody removed, or that were lost with the sound server, are back after this time.
const CHECK_INTERVAL: Duration = Duration::from_secs(10);
const SETTLE: Duration = Duration::from_millis(50);

/// What the panel shows about the sound of a bot.
#[derive(Clone, Default, PartialEq, Serialize)]
pub struct Status {
    pub sending: bool,
    /// Why nothing is sent.
    pub problem: String,
    pub receiving: Vec<Source>,
}

static STATUS: LazyLock<Mutex<HashMap<String, Status>>> = LazyLock::new(Default::default);
static CHANGED: Notify = Notify::const_new();

fn statuses() -> MutexGuard<'static, HashMap<String, Status>> { STATUS.lock().unwrap_or_else(|error| error.into_inner()) }

pub fn status(bot: &str) -> Value { json!(statuses().get(bot).cloned().unwrap_or_default()) }

/// Answers whether something changed.
fn report(bot: &str, change: impl FnOnce(&mut Status)) -> bool {
    {
        let mut statuses = statuses();
        let status = statuses.entry(bot.to_owned()).or_default();
        let before = status.clone();
        change(status);
        if *status == before { return false; }
    }
    super::notify(&state());
    true
}

/// The links, the settings or the paired bots changed.
pub fn changed() { CHANGED.notify_one(); }

/// The paired bots by their id on the local network, with their rules.
fn paired() -> Vec<(String, String, Rules)> {
    let state = state();
    state.lan.iter().map(|lan| (lan.lan_id.clone(), lan.name.clone(), state.rules(&lan.id))).collect()
}

fn name(bot: &str) -> String { state().lan.iter().find(|lan| lan.lan_id == bot).map(|lan| lan.name.clone()).unwrap_or_default() }

fn is_refused(bot: &str) -> bool { paired().iter().any(|(id, _, rules)| id == bot && rules.refuse_audio) }

/// The outputs of the paired bots and their microphones. The outputs have to be there before the routing is restored.
pub async fn sync_devices() -> Result<(), String> {
    let devices: Vec<Device> = paired().into_iter().flat_map(|(bot, name, rules)| {
        let microphones = if rules.refuse_audio { Vec::new() } else { rules.received_microphones };
        let microphones = microphones.into_iter().map(|microphone| Device::Microphone { bot: bot.clone(), id: microphone.id, name: format!("{} ({name})", microphone.name) }).collect::<Vec<_>>();
        std::iter::once(Device::Output { bot: bot.clone(), name: name.clone() }).chain(microphones)
    }).collect();
    bots::sync(&devices).await
}

async fn remember_microphones(bot: &str, microphones: Vec<RemoteMicrophone>) -> Result<(), String> {
    let id = {
        let state = state();
        let Some(lan) = state.lan.iter().find(|lan| lan.lan_id == bot) else { return Err("the bot is not paired any more".into()) };
        if state.rules(&lan.id).received_microphones == microphones { return Ok(()); }
        lan.id.clone()
    };
    super::change_rules(&id, |rules| rules.received_microphones = microphones).await.map(|_| ())
}

/// What a bot gets. A microphone that came from a bot is not sent on.
fn sources(bot: &str, rules: &Rules, microphones: &[microphones::Microphone]) -> Vec<Source> {
    let microphones = microphones.iter().filter(|microphone| rules.send_microphones.contains(&microphone.id) && !bots::is_from_bot(&microphone.source));
    let mix = bots::is_output_used(bot).then_some(Source::Mix);
    mix.into_iter().chain(microphones.map(|microphone| Source::Microphone { id: microphone.id.clone(), name: microphone.name.clone() })).take(wire::MAX_STREAMS).collect()
}

/// Once the audio interfaces are there.
pub fn start() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| { runtime::spawn(run()); });
}

async fn run() {
    let mut senders: HashMap<String, Sender> = HashMap::new();
    let mut told = String::new();
    loop {
        let paired = paired();
        let ids: Vec<String> = paired.iter().map(|(bot, ..)| bot.clone()).collect();
        // Everything that uses a device ends before the device does.
        senders.retain(|bot, _| ids.contains(bot));
        receive::keep(|bot| paired.iter().any(|(id, _, rules)| id == bot && !rules.refuse_audio));
        bots::unlink_gone(&ids).await;
        let problem = sync_devices().await.err().unwrap_or_default();
        if problem != told && !problem.is_empty() { log::warn(&format!("bot2bot: {problem}")); }
        told = problem;
        bots::remove_gone_interfaces(&ids).await;
        statuses().retain(|bot, _| ids.contains(bot));
        let microphones = microphones::all().await;
        for (bot, _, rules) in &paired {
            senders.entry(bot.clone()).or_insert_with(|| Sender::new(bot.clone())).set(sources(bot, rules, &microphones));
        }
        // A change while this ran is remembered.
        let _ = tokio::time::timeout(CHECK_INTERVAL, CHANGED.notified()).await;
        tokio::time::sleep(SETTLE).await;
    }
}

/// `parec` or `pacat` for a device. It ends when the device is gone: a recording must never go on with another source, and
/// a microphone must never be heard on the speakers.
#[cfg(not(test))]
fn sound_process(program: &str, device: &str, channels: usize) -> std::io::Result<tokio::process::Child> {
    use std::{os::fd::AsRawFd, process::Stdio};
    let is_recording = program == "parec";
    let mut command = tokio::process::Command::new(program);
    command.args(["--raw", "--format=s16le", &format!("--rate={}", wire::SAMPLE_RATE), &format!("--channels={channels}"), "--latency-msec=10", "--client-name=Streambot", "--stream-name=Bot2Bot", "-d", device]);
    for property in ["node.dont-fallback", "node.dont-reconnect", "node.dont-move"] { command.arg(format!("--property={property}=true")); }
    for property in ["state.restore-props", "state.restore-target"] { command.arg(format!("--property={property}=false")); }
    let child = command.stdin(if is_recording { Stdio::null() } else { Stdio::piped() }).stdout(if is_recording { Stdio::piped() } else { Stdio::null() }).stderr(Stdio::null()).kill_on_drop(true).spawn()?;
    if let Some(input) = &child.stdin {
        // The usual 64 KiB would be a third of a second of delay.
        // SAFETY: the descriptor is open, `input` owns it.
        if unsafe { libc::fcntl(input.as_raw_fd(), libc::F_SETPIPE_SZ, 4096) } < 0 { return Err(std::io::Error::last_os_error()); }
    }
    Ok(child)
}

/// The tests never reach the sound server.
#[cfg(test)]
fn sound_process(_program: &str, _device: &str, _channels: usize) -> std::io::Result<tokio::process::Child> { Err(std::io::Error::other("disabled in tests")) }

#[cfg(test)]
mod tests {
    use super::*;
    use microphones::Microphone;

    #[test]
    fn only_chosen_microphones_are_sent_and_none_of_another_bot() {
        let microphone = |id: &str, source: &str| Microphone::new(id.into(), id.to_uppercase(), source.into());
        let known = [microphone("a", "usb"), microphone("b", "usb2"), microphone("c", "streambot_microphone_x_y")];
        let rules = Rules { send_microphones: vec!["a".into(), "c".into(), "gone".into()], ..Rules::default() };
        assert_eq!(sources("nobody", &rules, &known), [Source::Microphone { id: "a".into(), name: "A".into() }]);
        assert!(sources("nobody", &Rules::default(), &known).is_empty());
    }
}
