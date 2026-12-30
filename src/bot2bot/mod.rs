//! Bot2Bot: alerts, macro triggers and events between bots, over the local network (`lan`) or relayed by
//! the cloud (Rust only). The cloud or the pairing vouches for the sender; `peers` decides what a sender may do here.
//!
//! What a macro or an alert gets from another bot is only in `${bot2bot....}`: it cannot replace the
//! variables of this bot, which macros may use in commands and requests. An event has its fields at the
//! top level as well, like the same event of this bot.
pub mod audio;
mod auto;
mod bitrate;
mod lan;
mod peers;
mod presence;
mod task;
mod watch;

use crate::{abstracts::{api::{api_error, FnApi}, macro_task::{MacroTask, Variables}}, cloud, config::integrations, internal::{log, runtime, state as boot}, macros::{self, js}, overlay::alerts, server::{apis::register, registry}, twitch};
use lan::{Hooks, Identity, Node, Outcome};
use peers::{AllRules, LanPeer, Peer, Rules};
use presence::Presence;
use serde_json::{json, Map, Value};
use std::{collections::HashMap, sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock}, time::{Duration, Instant}};
use tokio::sync::{mpsc, oneshot};

pub use task::register_task;
pub use watch::start as start_watching;

/// The variable with the origin of a message. A run that has it was started by another bot.
const ORIGIN: &str = "bot2bot";
/// The same limit as in the cloud: bots that keep answering each other stop here.
const MAX_HOPS: u64 = 3;
/// What a message sets off loses its origin on the way (a macro skips the song, the player reports a new
/// song). Whatever is sent this soon after a message counts as an answer to it.
const ANSWER_WINDOW: Duration = Duration::from_secs(5);
/// A message can arrive over the local network and again through the cloud when its reply was lost.
const DUPLICATE_WINDOW: Duration = Duration::from_secs(60);
/// The seconds an alert of another bot may ask for.
const ALERT_SECONDS: std::ops::RangeInclusive<f64> = 1.0..=300.0;

#[derive(Default)]
struct State {
    online: Vec<Peer>,
    lan: Vec<LanPeer>,
    rules: AllRules,
    /// When messages were run lately, with their hops.
    received: Vec<(Instant, u64)>,
    /// The ids of these messages.
    ids: Vec<(Instant, String)>,
    presence: Presence,
    /// Bots that just came online in the cloud, until `watch` looks for them on the local network.
    arrived: Vec<String>,
    /// What became of looking for bots of the cloud on the local network, for the panel.
    searches: HashMap<String, Value>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));

fn state() -> MutexGuard<'static, State> { STATE.lock().unwrap_or_else(|e| e.into_inner()) }

impl State {
    fn rules(&self, id: &str) -> Rules { self.rules.iter().find(|(peer, _)| peer == id).map(|(_, rules)| rules.clone()).unwrap_or_default() }

    /// Every bot the cloud listed and every paired one, then the configured ones that are neither (now).
    fn view(&self) -> Value {
        let mut list: Vec<Value> = Vec::new();
        let mut add = |peer: &Peer, known: bool| {
            let mut entry = self.rules(&peer.id).to_value();
            entry["id"] = json!(peer.id);
            entry["name"] = json!(peer.name);
            let lan = self.lan.iter().find(|lan| lan.id == peer.id);
            entry["online"] = json!(peer.online || lan.is_some_and(|lan| lan.online));
            entry["known"] = json!(known);
            entry["cloud"] = json!(self.online.iter().any(|listed| listed.id == peer.id));
            entry["lan"] = lan.map_or(Value::Null, |lan| json!({"online": lan.online, "problem": lan.problem}));
            entry["audio"] = lan.map_or(Value::Null, |lan| audio::status(&lan.lan_id));
            entry["audio_output"] = lan.map_or(Value::Null, |lan| json!(crate::audio::bots::output_sink(&lan.lan_id)));
            entry["search"] = self.searches.get(&peer.id).cloned().unwrap_or(Value::Null);
            list.push(entry);
        };
        for peer in &self.online { add(peer, true); }
        for lan in self.lan.iter().filter(|lan| !self.is_listed(&lan.id)) { add(&Peer { id: lan.id.clone(), name: lan.name.clone(), online: lan.online }, true); }
        for (id, rules) in self.rules.iter().filter(|(id, _)| !self.is_listed(id) && !self.lan.iter().any(|lan| lan.id == *id)) {
            add(&Peer { id: id.clone(), name: rules.name.clone(), online: false }, false);
        }
        let events: Vec<String> = crate::events::known_names().into_iter().filter(|name| peers::is_forwardable(name)).collect();
        json!({"peers": list, "events": events})
    }

    /// Whether the cloud lists a bot.
    fn is_listed(&self, id: &str) -> bool { self.online.iter().any(|peer| peer.id == id) }

    fn name(&self, id: &str) -> Option<String> {
        self.online.iter().find(|peer| peer.id == id).map(|peer| peer.name.clone()).or_else(|| self.lan.iter().find(|lan| lan.id == id).map(|lan| lan.name.clone()))
    }

    /// The bots that are online on either way.
    fn online_ids(&self) -> Vec<String> {
        let mut online: Vec<String> = self.online.iter().filter(|peer| peer.online).map(|peer| peer.id.clone()).chain(self.lan.iter().filter(|lan| lan.online).map(|lan| lan.id.clone())).collect();
        online.sort();
        online.dedup();
        online
    }

    /// The id of a bot given by id or, as in hand-written macros, by name. Macros made before a paired bot
    /// was registered in the cloud have its `lan_id`.
    fn resolve(&self, bot: &str) -> Option<String> {
        if self.name(bot).is_some() { return Some(bot.to_owned()); }
        self.lan.iter().find(|lan| lan.lan_id == bot).map(|lan| lan.id.clone())
            .or_else(|| self.online.iter().find(|peer| peer.name == bot).map(|peer| peer.id.clone()))
            .or_else(|| self.lan.iter().find(|lan| lan.name == bot).map(|lan| lan.id.clone()))
    }

    /// Which way a message takes: the paired bots to send it to directly, and who gets it from the cloud.
    fn route(&self, to: &Target) -> (Vec<LanPeer>, Option<Target>) {
        let Some(ids) = to else {
            let direct: Vec<LanPeer> = self.lan.iter().filter(|lan| lan.online).cloned().collect();
            if direct.is_empty() { return (direct, Some(None)); }
            let rest: Vec<String> = self.online.iter().filter(|peer| peer.online && !direct.iter().any(|lan| lan.id == peer.id)).map(|peer| peer.id.clone()).collect();
            return (direct, (!rest.is_empty()).then_some(Some(rest)));
        };
        // One that is offline is tried directly when the cloud does not know it either.
        let direct: Vec<LanPeer> = self.lan.iter().filter(|lan| ids.contains(&lan.id) && (lan.online || !self.is_listed(&lan.id))).cloned().collect();
        let rest: Vec<String> = ids.iter().filter(|id| !direct.iter().any(|lan| lan.id == **id)).cloned().collect();
        (direct, (!rest.is_empty()).then_some(Some(rest)))
    }
}

/// Held while the rules are written and taken over, so the memory never ends up older than the file.
static RULES_CHANGE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Called with the state locked, so the panels get the changes in order.
fn notify(state: &State) {
    registry::notify("notify_bot2bot_update", state.view());
    audio::changed();
}

pub async fn init() {
    let section = {
        let _change = RULES_CHANGE.lock().await;
        let section = integrations::section("bot2bot").await;
        let mut state = state();
        state.rules = peers::parse_all(&section);
        notify(&state);
        section
    };
    NODE.load(&section["lan"]);
}

// --- local network ---------------------------------------------------------------------------------

async fn own_identity() -> Identity {
    let cloud = integrations::section("cloud").await;
    let text = |key: &str| cloud[key].as_str().unwrap_or_default().to_owned();
    let name = Some(text("name")).filter(|name| !name.is_empty()).unwrap_or_else(cloud::hostname);
    Identity { name, cloud_id: text("instance_id"), port: crate::config::get().server.restport }
}

static NODE: LazyLock<Arc<Node>> = LazyLock::new(|| Node::new(Hooks {
    identity: Box::new(|| Box::pin(own_identity())),
    save: Box::new(|lan| Box::pin(async move {
        integrations::update(|document| {
            let section = document.entry("bot2bot").or_insert_with(|| json!({}));
            if !section.is_object() { *section = json!({}); }
            section["lan"] = lan;
            true
        }).await.map(|_| ())
    })),
    changed: Box::new(set_lan),
    receive: Box::new(|message| Box::pin(async move {
        let (done, result) = oneshot::channel();
        queue(message, Some(done));
        result.await.unwrap_or_else(|_| Err("the bot is stopping".into()))
    })),
}));

pub fn routes() -> axum::Router { NODE.routes().merge(audio::routes()) }

/// Takes over the paired bots. The rules of one that got an id from the cloud move there.
fn set_lan(list: Vec<LanPeer>) {
    let mut state = state();
    let renamed: Vec<(String, String)> = state.lan.iter()
        .filter_map(|old| list.iter().find(|new| new.lan_id == old.lan_id && new.id != old.id).map(|new| (old.id.clone(), new.id.clone()))).collect();
    state.lan = list;
    for (old, new) in &renamed { state.presence.rename(old, new); }
    notify(&state);
    drop(state);
    if renamed.is_empty() { return; }
    runtime::spawn(async move {
        let moved = store(|peers| for (old, new) in renamed {
            if let Some(rules) = peers.remove(&old) { peers.entry(new).or_insert(rules); }
        }).await;
        if let Err(error) = moved { log::warn(&format!("bot2bot rules not moved to the cloud id of the bot: {error}")); }
    });
}

// --- cloud messages --------------------------------------------------------------------------------

/// Takes over the bots the cloud lists. Without a cloud none is online.
pub fn set_peers(list: &Value) {
    let text = |peer: &Value, key: &str| peer[key].as_str().unwrap_or_default().to_owned();
    let mut state = state();
    let before: Vec<String> = state.online.iter().filter(|peer| peer.online).map(|peer| peer.id.clone()).collect();
    state.online = list.as_array().into_iter().flatten()
        .map(|peer| Peer { id: text(peer, "instance_id"), name: text(peer, "name"), online: peer["online"] == true })
        .filter(|peer| !peer.id.is_empty()).collect();
    state.arrived = state.online.iter().filter(|peer| peer.online && (!before.contains(&peer.id) || state.arrived.contains(&peer.id))).map(|peer| peer.id.clone()).collect();
    notify(&state);
}

/// `bot2bot_result`: what became of a message of this bot.
pub fn handle_result(message: &Value) {
    if let Some(error) = message["error"].as_str() { log::warn(&format!("bot2bot message refused by the cloud: {error}")); return; }
    let receivers: Vec<&Value> = message["receivers"].as_array().into_iter().flatten().collect();
    if receivers.is_empty() { log::warn("bot2bot message reached no other bot"); }
    for receiver in receivers.iter().filter(|receiver| receiver["delivered"] != true) {
        log::warn(&format!("bot2bot message not delivered, the bot is offline or too busy: {}", js::to_string(&receiver["name"])));
    }
}

/// `bot2bot_message`: one worker takes the messages in the order they arrived.
pub fn queue_message(message: Value) { if !auto::take(&message) { queue(message, None); } }

type Done = oneshot::Sender<Result<(), String>>;

/// `done` gets the result.
fn queue(message: Value, done: Option<Done>) {
    static QUEUE: OnceLock<mpsc::UnboundedSender<(Value, Option<Done>)>> = OnceLock::new();
    let queue = QUEUE.get_or_init(|| {
        let (queue, mut messages) = mpsc::unbounded_channel::<(Value, Option<Done>)>();
        runtime::spawn(async move { while let Some((message, done)) = messages.recv().await {
            let result = handle_message(message).await;
            if let Some(done) = done { let _ = done.send(result); }
        } });
        queue
    });
    let _ = queue.send((message, done));
}

/// Runs what another bot sent when its rules allow it.
async fn handle_message(message: Value) -> Result<(), String> {
    if !boot::is_ready() { log::warn("bot2bot message ignored while the backend is starting"); return Err("the bot is still starting".into()); }
    let from = js::to_string(&message["from"]["name"]);
    let kind = js::to_string(&message["kind"]);
    let result = receive(&message).await;
    match &result {
        Ok(()) => log::regular(&format!("bot2bot {kind} from {from}")),
        Err(reason) => log::warn(&format!("bot2bot {kind} from {from} ignored: {reason}")),
    }
    result
}

/// `Err` says why the message is not run.
async fn receive(message: &Value) -> Result<(), String> {
    let (kind, payload, from) = (message["kind"].as_str().unwrap_or_default(), &message["payload"], &message["from"]);
    let id = from["instance_id"].as_str().filter(|id| !id.is_empty()).ok_or("sender is missing")?;
    let hops = message["hops"].as_u64().unwrap_or(0);
    if hops >= MAX_HOPS { return Err("passed on too often".into()); }
    {
        let mut state = state();
        if let Some(reason) = state.rules(id).refusal(kind, payload) { return Err(reason); }
        let message_id = message["id"].as_str().unwrap_or_default();
        state.ids.retain(|(at, _)| at.elapsed() < DUPLICATE_WINDOW);
        if !message_id.is_empty() {
            if state.ids.iter().any(|(_, seen)| seen == message_id) { return Err("it arrived already".into()); }
            state.ids.push((Instant::now(), message_id.to_owned()));
        }
        state.received.push((Instant::now(), hops));
    }

    let sent = payload["variables"].as_object().cloned().unwrap_or_default();
    let origin = json!({"from": from["name"], "from_id": id, "kind": kind, "hops": hops, "variables": sent});
    let mut variables = Map::from_iter([(ORIGIN.to_owned(), origin)]);
    match kind {
        "alert" => show_alert(payload, variables).await,
        "macro" => {
            let name = payload["macro"].as_str().unwrap_or_default().to_owned();
            if macros::store::get_or_load(&name).await.is_none() { return Err(format!("macro {name} does not exist")); }
            // Macros can run for minutes; the next message does not wait for them.
            runtime::spawn(async move { macros::trigger(&name, variables).await; });
            Ok(())
        }
        _ => {
            let name = payload["event"].as_str().unwrap_or_default().to_owned();
            let sent = if name == watch::BITRATE_UNSTABLE { watch::about(from["name"].as_str().unwrap_or_default(), id, true, sent) } else { sent };
            if twitch::shield::is_active() { return Err("Shield Mode is active".into()); }
            if let Some(channel) = payload["twitch_channel_id"].as_str()
                && twitch::client().is_some_and(|client| client.primary_channel_id() == Some(channel)) {
                    return Err(format!("this bot gets {name} from Twitch itself"));
                }
            for (key, value) in sent { variables.entry(key).or_insert(value); }
            // Normally this only queues the event. One that bypasses the queue runs its macro here: the
            // messages behind it wait a moment to keep their order, but not until that macro is done.
            let run = runtime::spawn(async move { twitch::events::trigger_configured_event(&name, variables, None).await; });
            let _ = tokio::time::timeout(Duration::from_secs(1), run).await;
            Ok(())
        }
    }
}

/// The fields an alert may bring along. Its look and its macros come from the assets of this bot.
const ALERT_FIELDS: &[&str] = &["asset", "message", "speak", "locale", "voice", "duration", "icon"];

fn alert_fields(data: &Value) -> Map<String, Value> {
    ALERT_FIELDS.iter().filter_map(|key| data.get(*key).filter(|value| !value.is_null()).map(|value| ((*key).to_owned(), value.clone()))).collect()
}

/// The alert as this bot may show it: a duration the queue can handle and no placeholders, which would
/// show variables of this bot (the sender has filled in its own already).
fn safe_alert(payload: &Value) -> Value {
    let mut fields = alert_fields(payload);
    if let Some(duration) = fields.get("duration").filter(|duration| **duration != json!("tts")).map(js::to_number) {
        if duration.is_finite() { fields.insert("duration".into(), js::number(duration.clamp(*ALERT_SECONDS.start(), *ALERT_SECONDS.end()))); } else { fields.remove("duration"); }
    }
    if let Some(Value::String(message)) = fields.get_mut("message") { *message = message.replace("${", "$ {"); }
    Value::Object(fields)
}

async fn show_alert(payload: &Value, origin: Map<String, Value>) -> Result<(), String> {
    let data = safe_alert(payload);
    // The asset is one of this bot: it gets the same variables as when a macro shows it.
    let mut variables = macros::context::template_variables(&Value::Null);
    variables.extend(crate::variables::cached());
    variables.extend(origin);
    let variables = Variables::new(variables);
    let asset = data["asset"].as_str().unwrap_or_default();
    let shown = if !asset.is_empty() {
        if crate::overlay::assets::get(asset).await.is_none() { return Err(format!("asset {asset} does not exist")); }
        alerts::AlertMacroTask.handle("", data, &variables).await
    } else if js::truthy(&data["message"]) {
        alerts::DummyAlertMacroTask.handle("", data, &variables).await
    } else {
        return Err("alert has no asset and no message".into());
    };
    shown.map_err(|error| format!("{error:#}"))
}

// --- sending ---------------------------------------------------------------------------------------

/// Who gets a message: `None` is every other bot.
type Target = Option<Vec<String>>;

/// `to` of a macro task or an API call: missing or `all`, a bot, or a list of bots (id or name).
fn target(to: &Value) -> Result<Target, String> {
    let wanted: Vec<String> = match to {
        Value::Array(list) => list.iter().map(js::to_string).collect(),
        Value::Null => return Ok(None),
        one => vec![js::to_string(one)],
    };
    // An empty name is a variable that was not set: that must not reach every bot.
    if wanted.is_empty() || wanted.iter().any(|bot| bot.trim().is_empty()) { return Err("no bot selected".into()); }
    if wanted.iter().any(|bot| bot == "all") { return Ok(None); }
    let state = state();
    wanted.iter().map(|bot| state.resolve(bot).ok_or_else(|| format!("unknown bot: {bot}"))).collect::<Result<_, _>>().map(Some)
}

/// The payload of a message and what the cloud lists it as.
fn build(kind: &str, data: &Value) -> Result<(String, Value), String> {
    let variables = match &data["variables"] { Value::Object(variables) => variables.clone(), _ => Map::new() };
    let required = |key: &str| data[key].as_str().map(str::trim).filter(|name| !name.is_empty()).map(str::to_owned).ok_or(format!("{key} is required"));
    match kind {
        "alert" => {
            let mut payload = alert_fields(data);
            let name = data["asset"].as_str().unwrap_or_default().to_owned();
            if name.is_empty() && !js::truthy(&data["message"]) { return Err("asset or message is required".into()); }
            payload.insert("variables".into(), Value::Object(variables));
            Ok((name, Value::Object(payload)))
        }
        "macro" => { let name = required("macro")?; Ok((name.clone(), json!({"macro": name, "variables": variables}))) }
        "event" => {
            let name = twitch::events::normalize_config_name(&required("event")?);
            if !peers::is_forwardable(&name) { return Err(format!("{name} cannot be sent to other bots")); }
            Ok((name.clone(), event_payload(&name, variables)))
        }
        other => Err(format!("unknown bot2bot method: {other}")),
    }
}

fn event_payload(name: &str, mut variables: Map<String, Value>) -> Value {
    // The receiver counts its own events and interactions.
    for key in ["eventUuid", "interactionUuid", ORIGIN] { variables.remove(key); }
    let mut payload = json!({"event": name, "variables": variables});
    if name.starts_with("event_twitch_")
        && let Some(channel) = twitch::client().and_then(|client| client.primary_channel_id().map(str::to_owned)) { payload["twitch_channel_id"] = json!(channel); }
    payload
}

/// A message on its way. The bots of the local network answer, the cloud only passes it on.
#[derive(Debug)]
struct Sent { id: String, answers: Vec<oneshot::Receiver<Value>>, cloud: bool }

fn send(kind: &str, name: &str, payload: Value, to: Target, hops: u64) -> Result<Sent, String> {
    if hops >= MAX_HOPS { return Err("passed on too often, the bots trigger each other".into()); }
    let id = uuid::Uuid::new_v4().to_string();
    let message = json!({"type": "bot2bot_send", "id": id, "to": Value::Null, "kind": kind, "name": name, "hops": hops, "payload": payload});
    let through_cloud = |to: Target| { let mut message = message.clone(); message["to"] = json!(to); cloud::send_raw(message) };
    let (direct, rest) = state().route(&to);
    let cloud = match rest {
        None => false,
        Some(rest) if through_cloud(rest.clone()) => true,
        Some(_) if direct.is_empty() => return Err("no other bot is reachable: the cloud is not connected".into()),
        Some(_) => { log::warn("bot2bot message not sent to the bots of the cloud: it is not connected"); false }
    };
    let answers = direct.into_iter().map(|peer| {
        let (answer, receiver) = oneshot::channel();
        // Queued here, not in the task: that keeps the order of the messages.
        let outcome = NODE.send(&peer.lan_id, message.clone());
        let message = message.clone();
        runtime::spawn(async move { let _ = answer.send(finish_direct(peer, message, outcome).await); });
        receiver
    }).collect();
    Ok(Sent { id, answers, cloud })
}

/// Waits for the answer of a paired bot; the cloud is the second way to reach it.
async fn finish_direct(peer: LanPeer, mut message: Value, outcome: oneshot::Receiver<Outcome>) -> Value {
    let LanPeer { id, name, .. } = peer;
    let result = |via: &str, accepted: Value, error: Value| json!({"id": id, "name": name, "via": via, "accepted": accepted, "error": error});
    match outcome.await.unwrap_or_else(|_| Outcome::Unreachable("not paired any more".into())) {
        Outcome::Accepted => result("lan", json!(true), Value::Null),
        Outcome::Refused(reason) => {
            log::warn(&format!("bot2bot message refused by {name}: {reason}"));
            result("lan", json!(false), json!(reason))
        }
        Outcome::Unreachable(reason) => {
            message["to"] = json!([id]);
            let listed = state().is_listed(&id);
            if listed && cloud::send_raw(message) { return result("cloud", Value::Null, Value::Null); }
            log::warn(&format!("bot2bot message not delivered, {name} {reason}"));
            result("lan", json!(false), json!(reason))
        }
    }
}

/// One more than the message that started this run or that arrived just before, 0 without one.
fn next_hops(origin: Option<&Value>) -> u64 {
    let recent = {
        let mut state = state();
        state.received.retain(|(at, _)| at.elapsed() < ANSWER_WINDOW);
        state.received.iter().map(|(_, hops)| *hops).max()
    };
    origin.map(|origin| origin["hops"].as_u64().unwrap_or(0)).max(recent).map_or(0, |hops| hops.saturating_add(1))
}

/// Sends an event to the bots that are set to get it. An event of another bot is not passed on.
pub fn forward_event(name: &str, variables: &Map<String, Value>) {
    if variables.contains_key(ORIGIN) || variables.get("simulation") == Some(&json!(true)) { return; }
    let to: Vec<String> = {
        let state = state();
        state.online_ids().into_iter().filter(|id| state.rules(id).forward_events.iter().any(|event| event == name)).collect()
    };
    if to.is_empty() { return; }
    if let Err(error) = send("event", name, event_payload(name, variables.clone()), Some(to), next_hops(None)) { log::warn(&format!("event {name} not sent to other bots: {error}")); }
}

// --- APIs ------------------------------------------------------------------------------------------

async fn save_peer(data: &Value) -> Result<Value, String> {
    let id = data["id"].as_str().map(str::trim).filter(|id| !id.is_empty()).ok_or("id is required")?.to_owned();
    let given = Rules::from_value(data);
    // The sound has its own settings (`save_audio`), this request does not have them.
    change_rules(&id, |rules| *rules = Rules { name: String::new(), refuse_audio: rules.refuse_audio, send_microphones: std::mem::take(&mut rules.send_microphones), received_microphones: std::mem::take(&mut rules.received_microphones), ..given }).await
}

/// Changes what is stored about a bot that is known.
async fn change_rules(id: &str, change: impl FnOnce(&mut Rules)) -> Result<Value, String> {
    let name = {
        let state = state();
        state.name(id).or_else(|| state.rules.iter().find(|(peer, _)| peer == id).map(|(_, rules)| rules.name.clone())).ok_or("unknown bot")?
    };
    store(|peers| {
        let mut rules = peers.get(id).map(Rules::from_value).unwrap_or_default();
        change(&mut rules);
        rules.name = name;
        peers.insert(id.to_owned(), rules.to_value());
    }).await
}

/// `refuse_audio` and `send_microphones` of a bot, each one only when it is given.
async fn save_audio(data: &Value) -> Result<Value, String> {
    let id = data["id"].as_str().filter(|id| !id.is_empty()).ok_or("id is required")?;
    let given = Rules::from_value(data);
    let known = crate::webcam::microphones::all().await;
    if given.send_microphones.iter().any(|id| !known.iter().any(|microphone| microphone.id == *id)) { return Err("unknown microphone".into()); }
    change_rules(id, |rules| {
        if data["refuse_audio"].is_boolean() { rules.refuse_audio = given.refuse_audio; }
        if data["send_microphones"].is_array() { rules.send_microphones = given.send_microphones; }
    }).await
}

/// Looks for a bot of the cloud on the local network. The panel sees the result in the state.
async fn search(data: &Value) -> Result<Value, String> {
    let id = data["id"].as_str().filter(|id| !id.is_empty()).ok_or("id is required")?;
    if !state().online.iter().any(|peer| peer.id == id && peer.online) { return Err("this bot is not online in the cloud".into()); }
    auto::search(id).await;
    Ok(state().view())
}

async fn store(edit: impl FnOnce(&mut Map<String, Value>)) -> Result<Value, String> {
    let _change = RULES_CHANGE.lock().await;
    let rules = peers::change(edit).await.map_err(|error| format!("{error:#}"))?;
    let mut state = state();
    state.rules = rules;
    notify(&state);
    Ok(state.view())
}

/// `answers` has what each bot of the local network did with it, `cloud` whether others get it from the cloud.
async fn send_from_api(data: &Value) -> Result<Value, String> {
    let kind = data["kind"].as_str().unwrap_or_default();
    let (name, payload) = build(kind, data)?;
    let sent = send(kind, &name, payload, target(&data["to"])?, 0)?;
    let answers: Vec<Value> = futures_util::future::join_all(sent.answers).await.into_iter().flatten().collect();
    Ok(json!({"id": sent.id, "answers": answers, "cloud": sent.cloud}))
}

async fn show_code() -> Result<Value, String> {
    let addresses = crate::yolobox::network::interfaces().into_iter().map(|(address, _)| address).collect();
    let code = NODE.show_code(addresses).await.map_err(|error| format!("{error:#}"))?;
    Ok(json!({"code": code, "expires_in": lan::CODE_VALID.as_secs()}))
}

async fn join(data: &Value) -> Result<Value, String> {
    let code = data["code"].as_str().filter(|code| !code.trim().is_empty()).ok_or("code is required")?;
    let name = NODE.join(code).await.map_err(|error| format!("{error:#}"))?;
    Ok(json!({"name": name}))
}

/// Ends a pairing. The rules stay when the cloud still lists the bot.
async fn unpair(data: &Value) -> Result<Value, String> {
    let id = data["id"].as_str().filter(|id| !id.is_empty()).ok_or("id is required")?;
    if !NODE.unpair(id).await.map_err(|error| format!("{error:#}"))? { return Err("this bot is not paired".into()); }
    let listed = {
        let mut state = state();
        let listed = state.is_listed(id);
        if !listed { state.presence.forget(id); }
        listed
    };
    if listed { return Ok(state().view()); }
    store(|peers| { peers.remove(id); }).await
}

pub fn register_apis() -> Result<(), String> {
    register(FnApi::get("bot2bot", "bot2bot_get", |_| async { state().view() }))?;
    register(FnApi::post("bot2bot/peer/save", "bot2bot_peer_save", |data| async move { save_peer(&data).await.unwrap_or_else(api_error) }))?;
    register(FnApi::post("bot2bot/peer/remove", "bot2bot_peer_remove", |data| async move {
        let Some(id) = data["id"].as_str().map(str::to_owned) else { return api_error("id is required") };
        store(|peers| { peers.remove(&id); }).await.unwrap_or_else(api_error)
    }))?;
    register(FnApi::post("bot2bot/send", "bot2bot_send", |data| async move { send_from_api(&data).await.unwrap_or_else(api_error) }))?;
    register(FnApi::post("bot2bot/lan/code", "bot2bot_lan_code", |_| async { show_code().await.unwrap_or_else(api_error) }))?;
    register(FnApi::post("bot2bot/lan/search", "bot2bot_lan_search", |data| async move { search(&data).await.unwrap_or_else(api_error) }))?;
    register(FnApi::post("bot2bot/audio/save", "bot2bot_audio_save", |data| async move { save_audio(&data).await.unwrap_or_else(api_error) }))?;
    register(FnApi::post("bot2bot/lan/join", "bot2bot_lan_join", |data| async move { join(&data).await.unwrap_or_else(api_error) }))?;
    register(FnApi::post("bot2bot/lan/unpair", "bot2bot_lan_unpair", |data| async move { unpair(&data).await.unwrap_or_else(api_error) }))
}

/// The state is global: the tests that use it run one after the other.
#[cfg(test)]
pub static TEST_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
mod tests;
