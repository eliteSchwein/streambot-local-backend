//! The events about the bots themselves: another one connected or disconnected, and the stream of one is unstable.
use super::{bitrate::{self, Monitor, Trouble}, event_payload, own_identity, presence::{Change, Seen}, send, state, State};
use crate::{internal::{log, runtime, state as boot}, obs, twitch::events::trigger_configured_event};
use serde_json::{json, Map, Value};
use std::{collections::HashMap, time::{Duration, Instant}};

pub const CONNECTED: &str = "event_bot2bot_connected";
pub const DISCONNECTED: &str = "event_bot2bot_disconnected";
/// The only event that needs no permission: it is a report about the other bot, not something of the channel.
pub const BITRATE_UNSTABLE: &str = "event_bot2bot_bitrate_unstable";

const CHECK_INTERVAL: Duration = Duration::from_secs(1);

pub fn start() {
    runtime::spawn(async {
        loop {
            tokio::time::sleep(CHECK_INTERVAL).await;
            // The macros are not loaded before.
            if !boot::is_ready() { continue; }
            for change in changes(&mut state(), Instant::now()) { tell(change); }
            let arrived = std::mem::take(&mut state().arrived);
            super::auto::came_online(arrived);
        }
    });
    runtime::spawn(async {
        let mut monitors = HashMap::new();
        loop {
            tokio::time::sleep(bitrate::INTERVAL).await;
            if boot::is_ready() { check_streams(&mut monitors).await; }
        }
    });
}

pub(super) fn changes(state: &mut State, now: Instant) -> Vec<Change> {
    let mut seen: Vec<Seen> = state.online.iter().map(|peer| Seen { id: peer.id.clone(), name: peer.name.clone(), online: peer.online, reason: "it is offline".into() }).collect();
    for lan in &state.lan {
        match seen.iter_mut().find(|seen| seen.id == lan.id) {
            // One of the two ways is enough.
            Some(seen) => seen.online |= lan.online,
            None => seen.push(Seen { id: lan.id.clone(), name: lan.name.clone(), online: lan.online, reason: lan.problem.clone() }),
        }
    }
    let gone = if state.online.is_empty() { "this bot is not connected to the cloud" } else { "it is not registered any more" };
    state.presence.update(now, &seen, gone)
}

fn tell(change: Change) {
    let Change { id, name, connected, reason } = change;
    let label = if connected { log::regular(&format!("bot2bot: {name} is connected")); format!("Bot2Bot: {name} connected") }
        else { log::warn(&format!("bot2bot: {name} is disconnected: {reason}")); format!("Bot2Bot: {name} disconnected") };
    let mut variables = Map::from_iter([("bot".to_owned(), json!(name)), ("botId".to_owned(), json!(id)), ("connected".to_owned(), json!(connected))]);
    if !connected { variables.insert("reason".into(), json!(reason)); }
    runtime::spawn(async move { trigger_configured_event(if connected { CONNECTED } else { DISCONNECTED }, variables, Some(label)).await });
}

async fn check_streams(monitors: &mut HashMap<String, Monitor>) {
    let connections = obs::connected_names();
    monitors.retain(|name, _| connections.contains(name));
    for name in connections {
        let Some(socket) = obs::socket(&name) else { continue };
        let Ok(status) = socket.call("GetStreamStatus", None).await else { continue };
        if let Some(trouble) = monitors.entry(name.clone()).or_default().sample(Instant::now(), &status) { report(&name, trouble).await; }
    }
}

/// Runs the event here and on every bot that is connected.
async fn report(connection: &str, trouble: Trouble) {
    let own = own_identity().await;
    log::warn(&format!("the stream of OBS {connection} is unstable: {} kbit/s instead of {}, {} % dropped frames{}", trouble.kbps, trouble.usual_kbps, trouble.dropped_percent, if trouble.reconnecting { ", reconnecting" } else { "" }));
    let variables = trouble_variables(connection, &trouble);
    let to = state().online_ids();
    if !to.is_empty() && let Err(error) = send("event", BITRATE_UNSTABLE, event_payload(BITRATE_UNSTABLE, variables.clone()), Some(to), 0) {
        log::warn(&format!("the other bots do not know about the unstable stream: {error}"));
    }
    let variables = about(&own.name, &own.cloud_id, false, variables);
    runtime::spawn(async move { trigger_configured_event(BITRATE_UNSTABLE, variables, Some("Bot2Bot: unstable bitrate".into())).await });
}

fn trouble_variables(connection: &str, trouble: &Trouble) -> Map<String, Value> {
    let fields = json!({"connectionName": connection, "bitrateKbps": trouble.kbps, "usualBitrateKbps": trouble.usual_kbps, "droppedFramesPercent": trouble.dropped_percent, "reconnecting": trouble.reconnecting});
    fields.as_object().cloned().unwrap_or_default()
}

/// Names the bot an unstable stream is from. A sender cannot pass itself off as another one.
pub(super) fn about(name: &str, id: &str, remote: bool, mut variables: Map<String, Value>) -> Map<String, Value> {
    for (key, value) in [("bot", json!(name)), ("botId", json!(id)), ("remote", json!(remote))] { variables.insert(key.into(), value); }
    variables
}
