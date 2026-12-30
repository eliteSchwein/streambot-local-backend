//! Bot2Bot without the cloud: bots on the local network talk to each other over the REST port.
//!
//! Two bots are paired with a code that one shows and the user pastes into the other. It holds a random
//! key, so no key crosses the network, and both derive the key they keep from it. Every request and reply
//! carries an HMAC of that key. They are not encrypted.
//!
//! Against replays the receiver has a session id per start and remembers the last counter of each bot. A
//! sender that is out of step gets both in a signed reply and tries again, so clocks do not matter.
use crate::{bot2bot::peers::LanPeer, internal::{log, runtime}, macros::js};
use anyhow::{anyhow, bail, ensure, Context, Result};
use axum::{extract::{ConnectInfo, DefaultBodyLimit, State}, http::StatusCode, response::{IntoResponse, Response}, routing::post, Json, Router};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use futures_util::future::BoxFuture;
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Sha256;
use std::{collections::VecDeque, net::{IpAddr, Ipv4Addr, SocketAddr}, sync::{Arc, LazyLock, Mutex, MutexGuard}, time::{Duration, Instant}};
use tokio::sync::{mpsc, oneshot};

const PATH: &str = "/bot2bot/lan";
const CODE_PREFIX: &str = "sb2b1.";
pub const CODE_VALID: Duration = Duration::from_secs(600);
/// The other bot uses it within seconds.
const AGREED_VALID: Duration = Duration::from_secs(60);
const HELLO_INTERVAL: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Longer than the receiver needs for a message, see `receive`.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
/// The same limits as in the cloud.
const MAX_PAYLOAD: usize = 32 * 1024;
const MAX_MESSAGES: usize = 60;
const MESSAGE_WINDOW: Duration = Duration::from_secs(10);
/// A message with its envelope, in which quotes are escaped.
const MAX_REQUEST: usize = 128 * 1024;
const MAX_REPLY: usize = 16 * 1024;
const MAX_QUEUED: usize = 100;
const MAX_ADDRESSES: usize = 8;
const MAX_NAME: usize = 60;

/// What a bot gets that is not paired, or that sends a used or expired code.
const UNKNOWN: &str = "does not know this bot (any more), pair them again";

pub type Key = [u8; 32];

/// A paired bot as it is stored.
#[derive(Clone, Serialize, Deserialize)]
struct Bot {
    id: String,
    name: String,
    /// Its id in the cloud when it has one: that makes it the same bot as the one the cloud lists.
    #[serde(default)]
    cloud_id: String,
    address: Ipv4Addr,
    port: u16,
    #[serde(with = "key_text")]
    key: Key,
}

mod key_text {
    use super::*;
    pub fn serialize<S: serde::Serializer>(key: &Key, serializer: S) -> Result<S::Ok, S::Error> { serializer.serialize_str(&URL_SAFE_NO_PAD.encode(key)) }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Key, D::Error> {
        let bytes = URL_SAFE_NO_PAD.decode(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)?;
        bytes.try_into().map_err(|_| serde::de::Error::custom("wrong key length"))
    }
}

/// What the pairing code holds.
#[derive(Serialize, Deserialize)]
pub struct Code {
    pub id: String,
    pub addresses: Vec<Ipv4Addr>,
    pub port: u16,
    #[serde(with = "key_text")]
    pub key: Key,
}

/// How to reach a paired bot, for connections next to the messages.
#[derive(Clone)]
pub struct Contact { pub own_id: String, pub id: String, pub address: Ipv4Addr, pub port: u16, pub key: Key }

#[derive(Serialize, Deserialize)]
struct Envelope {
    from: String,
    to: String,
    body: String,
    mac: String,
}

#[derive(Serialize, Deserialize)]
struct Reply { body: String, mac: String }

/// This bot, as it introduces itself.
#[derive(Clone, Default)]
pub struct Identity { pub name: String, pub cloud_id: String, pub port: u16 }

/// What became of a message.
#[derive(Debug, PartialEq)]
pub enum Outcome { Accepted, Refused(String), Unreachable(String) }

struct Outgoing { message: Value, done: oneshot::Sender<Outcome> }

/// A paired bot at runtime.
struct Link {
    bot: Bot,
    queue: mpsc::Sender<Outgoing>,
    /// Whether the last request to it worked, and why not.
    online: bool,
    problem: String,
    /// The last counter it used in this session.
    counter: u64,
    received: VecDeque<Instant>,
}

#[derive(Default)]
struct Links {
    id: String,
    list: Vec<Link>,
    pending: Option<(Key, Instant)>,
    /// Keys agreed on through the cloud, see `auto`. Each works once, like a code.
    agreed: Vec<(Key, Instant)>,
    /// The bots of the cloud that were unpaired here: they are not paired again automatically.
    declined: Vec<String>,
}

/// The connection to the rest of the bot; the tests run two bots in one process.
pub struct Hooks {
    pub identity: Box<dyn Fn() -> BoxFuture<'static, Identity> + Send + Sync>,
    pub save: Box<dyn Fn(Value) -> BoxFuture<'static, Result<()>> + Send + Sync>,
    pub changed: Box<dyn Fn(Vec<LanPeer>) + Send + Sync>,
    /// Runs a message like one of the cloud; `Err` says why not.
    pub receive: Box<dyn Fn(Value) -> BoxFuture<'static, Result<(), String>> + Send + Sync>,
}

pub struct Node {
    hooks: Hooks,
    session: String,
    links: Mutex<Links>,
    /// Held while the bots are written, so the file never ends up older than the memory.
    saving: tokio::sync::Mutex<()>,
}

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).connect_timeout(CONNECT_TIMEOUT).timeout(REQUEST_TIMEOUT).build().unwrap_or_default()
});

pub fn mac(key: &Key, parts: Value) -> Hmac<Sha256> {
    // A JSON list keeps the parts apart, whatever they contain.
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes keys of any length");
    mac.update(parts.to_string().as_bytes());
    mac
}

pub fn sign(key: &Key, parts: Value) -> String { URL_SAFE_NO_PAD.encode(mac(key, parts).finalize().into_bytes()) }

pub fn is_signed(key: &Key, parts: Value, signature: &str) -> bool {
    URL_SAFE_NO_PAD.decode(signature).is_ok_and(|signature| mac(key, parts).verify_slice(&signature).is_ok())
}

fn derive_key(code: &Key, joining_nonce: &str, showing_nonce: &str) -> Key { mac(code, json!(["key", joining_nonce, showing_nonce])).finalize().into_bytes().into() }

pub fn nonce() -> String { URL_SAFE_NO_PAD.encode(rand::random::<[u8; 16]>()) }

/// Private networks, this machine, and 100.64.0.0/10, which VPNs such as Tailscale use.
pub fn is_local(address: Ipv4Addr) -> bool {
    let [a, b, ..] = address.octets();
    address.is_private() || address.is_loopback() || address.is_link_local() || (a == 100 && (64..128).contains(&b))
}

fn clean_name(name: &str) -> String { name.chars().filter(|ch| !ch.is_control()).take(MAX_NAME).collect::<String>().trim().to_owned() }

fn text(value: &Value, key: &str) -> String { value[key].as_str().unwrap_or_default().to_owned() }

/// Sends a signed request; only a reply with a valid signature is answered.
async fn request(address: Ipv4Addr, port: u16, key: &Key, from: &str, to: &str, body: Value) -> Result<Value, String> {
    let body = body.to_string();
    let signature = sign(key, json!(["request", from, to, body]));
    let envelope = Envelope { from: from.into(), to: to.into(), body, mac: signature.clone() };
    let mut response = CLIENT.post(format!("http://{address}:{port}{PATH}")).json(&envelope).send().await.map_err(|_| format!("not reachable at {address}:{port}"))?;
    if response.status() == StatusCode::UNAUTHORIZED { return Err(UNKNOWN.into()); }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "connection lost")? {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > MAX_REPLY { return Err("sent an invalid reply".into()); }
    }
    let reply: Reply = serde_json::from_slice(&bytes).map_err(|_| "sent an invalid reply")?;
    if !is_signed(key, json!(["reply", signature, reply.body]), &reply.mac) { return Err("sent a reply with a wrong signature".into()); }
    serde_json::from_str(&reply.body).map_err(|_| "sent an invalid reply".into())
}

impl Bot {
    /// The id its rules are stored by.
    fn peer_id(&self) -> &str { if self.cloud_id.is_empty() { &self.id } else { &self.cloud_id } }
}

impl Links {
    fn find(&mut self, id: &str) -> Option<&mut Link> { self.list.iter_mut().find(|link| link.bot.id == id) }

    /// Whether a key is valid for pairing.
    fn is_pending(&self, key: &Key) -> bool { self.pending.iter().chain(&self.agreed).any(|(pending, until)| pending == key && *until > Instant::now()) }

    fn use_up(&mut self, key: &Key) {
        self.pending.take_if(|(pending, _)| pending == key);
        self.agreed.retain(|(agreed, until)| agreed != key && *until > Instant::now());
    }

    fn peers(&self) -> Vec<LanPeer> {
        self.list.iter().map(|link| LanPeer { lan_id: link.bot.id.clone(), id: link.bot.peer_id().to_owned(), name: link.bot.name.clone(), online: link.online, problem: link.problem.clone() }).collect()
    }
}

impl Node {
    pub fn new(hooks: Hooks) -> Arc<Self> {
        Arc::new(Self { hooks, session: nonce(), links: Mutex::default(), saving: tokio::sync::Mutex::new(()) })
    }

    fn links(&self) -> MutexGuard<'_, Links> { self.links.lock().unwrap_or_else(|error| error.into_inner()) }

    /// Called with the links locked, so the changes are told in order.
    fn tell(&self, links: &Links) { (self.hooks.changed)(links.peers()); }

    /// Takes over the stored bots. The ones that stay keep their counters.
    pub fn load(self: &Arc<Self>, stored: &Value) {
        let mut links = self.links();
        let id = text(stored, "id");
        if !id.is_empty() { links.id = id; } else if links.id.is_empty() { links.id = uuid::Uuid::new_v4().to_string(); }
        let bots: Vec<Bot> = stored["bots"].as_array().into_iter().flatten().filter_map(|bot| match serde_json::from_value(bot.clone()) {
            Ok(bot) => Some(bot),
            Err(error) => { log::warn(&format!("bot2bot: a stored bot of the local network is ignored: {error}")); None }
        }).collect();
        links.declined = stored["declined"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
        links.list.retain(|link| bots.iter().any(|bot| bot.id == link.bot.id && bot.key == link.bot.key));
        for bot in bots { if links.find(&bot.id).is_none() { self.add(&mut links, bot); } }
        self.tell(&links);
    }

    /// Replaces an older pairing with the same bot.
    fn add(self: &Arc<Self>, links: &mut Links, bot: Bot) {
        links.declined.retain(|id| bot.cloud_id != *id);
        links.list.retain(|link| link.bot.id != bot.id && (bot.cloud_id.is_empty() || link.bot.cloud_id != bot.cloud_id));
        let (queue, messages) = mpsc::channel(MAX_QUEUED);
        runtime::spawn(self.clone().run_link(bot.id.clone(), messages));
        links.list.push(Link { bot, queue, online: false, problem: String::new(), counter: 0, received: VecDeque::new() });
    }

    async fn save(&self) -> Result<()> {
        let _saving = self.saving.lock().await;
        let stored = {
            let links = self.links();
            json!({"id": links.id, "bots": links.list.iter().map(|link| &link.bot).collect::<Vec<_>>(), "declined": links.declined})
        };
        (self.hooks.save)(stored).await
    }

    // --- pairing -----------------------------------------------------------------------------------

    /// A code for one other bot. A new one replaces the last.
    pub async fn show_code(&self, addresses: Vec<Ipv4Addr>) -> Result<String> {
        let addresses: Vec<Ipv4Addr> = addresses.into_iter().filter(|address| is_local(*address)).take(MAX_ADDRESSES).collect();
        ensure!(!addresses.is_empty(), "this bot is not connected to a local network");
        let port = (self.hooks.identity)().await.port;
        let key: Key = rand::random();
        let mut links = self.links();
        links.pending = Some((key, Instant::now() + CODE_VALID));
        Ok(format!("{CODE_PREFIX}{}", URL_SAFE_NO_PAD.encode(serde_json::to_vec(&Code { id: links.id.clone(), addresses, port, key })?)))
    }

    /// Pairs with the bot that shows `code`. Answers its name.
    pub async fn join(self: &Arc<Self>, code: &str) -> Result<String> {
        let encoded = code.trim().strip_prefix(CODE_PREFIX).ok_or_else(|| anyhow!("this is not a pairing code"))?;
        self.join_with(URL_SAFE_NO_PAD.decode(encoded).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).context("the pairing code is incomplete")?).await
    }

    pub fn own_id(&self) -> String { self.links().id.clone() }

    /// Lets the bot that knows this key pair once, like a shown code.
    pub fn expect(&self, key: Key) {
        let mut links = self.links();
        links.agreed.retain(|(_, until)| *until > Instant::now());
        links.agreed.push((key, Instant::now() + AGREED_VALID));
    }

    pub fn has_declined(&self, cloud_id: &str) -> bool { self.links().declined.iter().any(|id| id == cloud_id) }

    /// Whether the bot of the cloud needs a (new) pairing.
    pub fn needs_pairing(&self, cloud_id: &str) -> bool { !self.links().list.iter().any(|link| link.bot.cloud_id == cloud_id && (link.online || link.problem != UNKNOWN)) }

    pub fn contact(&self, id: &str) -> Option<Contact> {
        let mut links = self.links();
        let own_id = links.id.clone();
        links.find(id).map(|link| Contact { own_id, id: link.bot.id.clone(), address: link.bot.address, port: link.bot.port, key: link.bot.key })
    }

    pub async fn join_with(self: &Arc<Self>, code: Code) -> Result<String> {
        let own_id = self.links().id.clone();
        ensure!(code.id != own_id, "this code is from this bot, enter it on the other one");
        let own = (self.hooks.identity)().await;
        let joining_nonce = nonce();
        let body = json!({"kind": "pair", "nonce": joining_nonce, "name": own.name, "cloud_id": own.cloud_id, "port": own.port});

        let mut problems = Vec::new();
        for address in code.addresses.iter().copied().filter(|address| is_local(*address)).take(MAX_ADDRESSES) {
            let reply = match request(address, code.port, &code.key, &own_id, &code.id, body.clone()).await {
                Ok(reply) => reply,
                Err(problem) => { problems.push(problem); continue; }
            };
            if let Some(error) = reply["error"].as_str() { bail!("the other bot refused: {error}"); }
            let bot = Bot { id: code.id, name: clean_name(&text(&reply, "name")), cloud_id: text(&reply, "cloud_id"), address, port: code.port, key: derive_key(&code.key, &joining_nonce, &text(&reply, "nonce")) };
            let name = bot.name.clone();
            {
                let mut links = self.links();
                self.add(&mut links, bot);
                self.tell(&links);
            }
            self.save().await?;
            log::success(&format!("bot2bot: paired with {name} on the local network"));
            return Ok(name);
        }
        if problems.iter().any(|problem| problem == UNKNOWN) { bail!("the code has expired or was used already, create a new one"); }
        bail!("the other bot was not found: {}", problems.join(", "))
    }

    /// Answers whether there was a pairing with the bot whose rules have this id.
    pub async fn unpair(&self, peer_id: &str) -> Result<bool> {
        let removed = {
            let mut links = self.links();
            let before = links.list.len();
            links.list.retain(|link| link.bot.peer_id() != peer_id);
            if links.list.len() != before && !links.declined.iter().any(|id| id == peer_id) { links.declined.push(peer_id.to_owned()); }
            self.tell(&links);
            links.list.len() != before
        };
        if removed { self.save().await?; }
        Ok(removed)
    }

    // --- receiving ---------------------------------------------------------------------------------

    /// `None` when the request is not from a paired bot, or not from the one it says.
    async fn answer(self: &Arc<Self>, source: Ipv4Addr, envelope: &Envelope) -> Option<Reply> {
        let signed = |key: &Key| is_signed(key, json!(["request", envelope.from, envelope.to, envelope.body]), &envelope.mac);
        let (key, pairing) = {
            let mut links = self.links();
            if envelope.to != links.id || envelope.from == links.id { return None; }
            match links.find(&envelope.from).map(|link| link.bot.key).filter(signed) {
                Some(key) => (key, false),
                None => (links.pending.iter().chain(&links.agreed).find(|(key, until)| *until > Instant::now() && signed(key))?.0, true),
            }
        };
        let body: Value = serde_json::from_str(&envelope.body).ok()?;
        let answer = match (pairing, body["kind"].as_str()) {
            (true, Some("pair")) => self.pair(source, &envelope.from, &key, &body).await,
            (false, Some("hello" | "message")) => self.take(source, &envelope.from, &body).await,
            _ => json!({"error": "unknown request"}),
        }.to_string();
        Some(Reply { mac: sign(&key, json!(["reply", envelope.mac, answer])), body: answer })
    }

    async fn pair(self: &Arc<Self>, source: Ipv4Addr, id: &str, code: &Key, body: &Value) -> Value {
        let own = (self.hooks.identity)().await;
        let Some(port) = body["port"].as_u64().and_then(|port| u16::try_from(port).ok()).filter(|port| *port != 0) else { return json!({"error": "port is missing"}) };
        let (showing_nonce, name) = (nonce(), clean_name(&text(body, "name")));
        {
            let mut links = self.links();
            // Another request may have used the code in the meantime.
            if !links.is_pending(code) { return json!({"error": "the code was used already"}); }
            links.use_up(code);
            let bot = Bot { id: id.to_owned(), name: name.clone(), cloud_id: text(body, "cloud_id"), address: source, port, key: derive_key(code, &text(body, "nonce"), &showing_nonce) };
            self.add(&mut links, bot);
            self.tell(&links);
        }
        if let Err(error) = self.save().await { log::warn(&format!("bot2bot: the pairing with {name} is not saved: {error:#}")); }
        log::success(&format!("bot2bot: paired with {name} on the local network"));
        json!({"nonce": showing_nonce, "name": own.name, "cloud_id": own.cloud_id})
    }

    /// A signed request of a paired bot.
    async fn take(&self, source: Ipv4Addr, id: &str, body: &Value) -> Value {
        let is_message = body["kind"] == "message";
        let (from, moved) = {
            let mut links = self.links();
            let Some(link) = links.find(id) else { return json!({"error": "not paired"}) };
            let counter = body["counter"].as_u64().unwrap_or(0);
            if body["session"] != json!(self.session) || counter <= link.counter { return json!({"retry": true, "session": self.session, "counter": link.counter}); }
            link.counter = counter;
            if is_message {
                link.received.retain(|at| at.elapsed() < MESSAGE_WINDOW);
                if link.received.len() >= MAX_MESSAGES { return json!({"error": "too many messages"}); }
                link.received.push_back(Instant::now());
            }
            // Its address changes with DHCP, and it can be registered in the cloud after the pairing.
            let (name, cloud_id) = (clean_name(&text(body, "name")), text(body, "cloud_id"));
            let bot = &mut link.bot;
            let port = body["port"].as_u64().and_then(|port| u16::try_from(port).ok()).filter(|port| *port != 0).unwrap_or(bot.port);
            let cloud_id = if cloud_id.is_empty() { bot.cloud_id.clone() } else { cloud_id };
            let moved = (&bot.name, &bot.cloud_id, bot.address, bot.port) != (&name, &cloud_id, source, port);
            (bot.name, bot.cloud_id, bot.address, bot.port) = (name, cloud_id, source, port);
            let from = json!({"instance_id": bot.peer_id(), "name": bot.name});
            if moved { self.tell(&links); }
            (from, moved)
        };
        if moved && let Err(error) = self.save().await { log::warn(&format!("bot2bot: the new address of a bot is not saved: {error:#}")); }
        if !is_message { return json!({"ok": true}); }

        let sent = &body["message"];
        if sent["payload"].to_string().len() > MAX_PAYLOAD { return json!({"error": "message is too large"}); }
        let message = json!({"id": sent["id"], "from": from, "kind": sent["kind"], "hops": sent["hops"], "payload": sent["payload"]});
        match (self.hooks.receive)(message).await { Ok(()) => json!({"ok": true}), Err(reason) => json!({"error": reason}) }
    }

    pub fn routes(self: &Arc<Self>) -> Router {
        Router::new().route(PATH, post(handle)).layer(DefaultBodyLimit::max(MAX_REQUEST)).with_state(self.clone())
    }

    // --- sending -----------------------------------------------------------------------------------

    /// Queues a message for a bot. The answer comes when the bot has taken or refused it.
    pub fn send(&self, lan_id: &str, message: Value) -> oneshot::Receiver<Outcome> {
        let (done, outcome) = oneshot::channel();
        let unsent = |done: oneshot::Sender<Outcome>, reason: &str| { let _ = done.send(Outcome::Unreachable(reason.into())); };
        if message["payload"].to_string().len() > MAX_PAYLOAD { let _ = done.send(Outcome::Refused("message is too large".into())); return outcome; }
        match self.links().find(lan_id) {
            None => unsent(done, "not paired"),
            Some(link) => if let Err(error) = link.queue.try_send(Outgoing { message, done }) { unsent(error.into_inner().done, "too many messages are waiting"); },
        }
        outcome
    }

    /// Sends to one bot, in order, and looks for it in between.
    async fn run_link(self: Arc<Self>, id: String, mut messages: mpsc::Receiver<Outgoing>) {
        let (mut session, mut counter) = (String::new(), 0u64);
        let mut hello = tokio::time::interval(HELLO_INTERVAL);
        hello.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                next = messages.recv() => {
                    let Some(Outgoing { message, done }) = next else { return };
                    let outcome = self.exchange(&id, &mut session, &mut counter, json!({"kind": "message", "message": message})).await;
                    let _ = done.send(outcome);
                }
                _ = hello.tick() => { self.exchange(&id, &mut session, &mut counter, json!({"kind": "hello"})).await; }
            }
        }
    }

    async fn exchange(&self, id: &str, session: &mut String, counter: &mut u64, mut body: Value) -> Outcome {
        let own = (self.hooks.identity)().await;
        (body["name"], body["cloud_id"], body["port"]) = (json!(own.name), json!(own.cloud_id), json!(own.port));
        let mut problem = "is out of step".to_owned();
        for _ in 0..2 {
            let (own_id, bot) = {
                let mut links = self.links();
                let own_id = links.id.clone();
                let Some(link) = links.find(id) else { return Outcome::Unreachable("not paired".into()) };
                (own_id, link.bot.clone())
            };
            *counter += 1;
            (body["session"], body["counter"]) = (json!(session), json!(counter));
            match request(bot.address, bot.port, &bot.key, &own_id, id, body.clone()).await {
                Ok(reply) if reply["retry"] == true => { *session = text(&reply, "session"); *counter = reply["counter"].as_u64().unwrap_or(0); }
                Ok(reply) => {
                    self.set_online(id, None);
                    return match reply.get("error") { None => Outcome::Accepted, Some(error) => Outcome::Refused(js::to_string(error)) };
                }
                Err(error) => { problem = error; break; }
            }
        }
        self.set_online(id, Some(&problem));
        Outcome::Unreachable(problem)
    }

    fn set_online(&self, id: &str, problem: Option<&str>) {
        let mut links = self.links();
        let Some(link) = links.find(id) else { return };
        let (online, problem) = (problem.is_none(), problem.unwrap_or_default());
        if link.online == online && link.problem == problem { return; }
        if link.online != online { log::regular(&format!("bot2bot: {} is {} on the local network", link.bot.name, if online { "online" } else { "offline" })); }
        (link.online, link.problem) = (online, problem.to_owned());
        self.tell(&links);
    }
}

async fn handle(State(node): State<Arc<Node>>, ConnectInfo(source): ConnectInfo<SocketAddr>, Json(envelope): Json<Envelope>) -> Response {
    let IpAddr::V4(address) = source.ip().to_canonical() else { return StatusCode::FORBIDDEN.into_response() };
    if !is_local(address) { return StatusCode::FORBIDDEN.into_response(); }
    match node.answer(address, &envelope).await {
        Some(reply) => Json(reply).into_response(),
        None => StatusCode::UNAUTHORIZED.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bot with its own server, and what it stored and received.
    struct TestBot { node: Arc<Node>, port: u16, saved: Arc<Mutex<Value>>, received: Arc<Mutex<Vec<Value>>>, server: Option<tokio::runtime::Runtime> }

    /// With its own runtime, so stopping it also closes the connections that are open.
    impl Drop for TestBot {
        fn drop(&mut self) {
            // Without its links the node stops saying hello.
            self.node.links().list.clear();
            if let Some(server) = self.server.take() { server.shutdown_background(); }
        }
    }

    /// Until its first hello is answered, so none is on its way any more when it stops.
    async fn settle(bot: &TestBot) {
        for _ in 0..300 {
            if bot.node.links().list[0].online { return; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the other bot does not answer");
    }

    async fn bot(name: &'static str, cloud_id: &'static str, stored: Value, port: u16) -> TestBot {
        let server = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let listener = server.spawn(async move {
            for _ in 0..200 {
                if let Ok(listener) = tokio::net::TcpListener::bind(("127.0.0.1", port)).await { return listener; }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("port {port} stays in use");
        }).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (saved, received) = (Arc::new(Mutex::new(Value::Null)), Arc::new(Mutex::new(Vec::new())));
        let (save, receive) = (saved.clone(), received.clone());
        let node = Node::new(Hooks {
            identity: Box::new(move || Box::pin(async move { Identity { name: name.into(), cloud_id: cloud_id.into(), port } })),
            save: Box::new(move |value| { *save.lock().unwrap() = value; Box::pin(async { Ok(()) }) }),
            changed: Box::new(|_| ()),
            receive: Box::new(move |message| {
                let refused = message["payload"]["macro"] == "secret";
                receive.lock().unwrap().push(message);
                Box::pin(async move { if refused { Err("macro secret not allowed".into()) } else { Ok(()) } })
            }),
        });
        node.load(&stored);
        let app = node.routes().into_make_service_with_connect_info::<SocketAddr>();
        server.spawn(async move { axum::serve(listener, app).await.unwrap(); });
        TestBot { node, port, saved, received, server: Some(server) }
    }

    async fn pair(first: &TestBot, second: &TestBot) {
        let code = first.node.show_code(vec![Ipv4Addr::LOCALHOST]).await.unwrap();
        second.node.join(&code).await.unwrap();
    }

    fn other(bot: &TestBot) -> String { bot.node.links().list[0].bot.id.clone() }

    fn message(name: &str) -> Value { json!({"id": name, "kind": "macro", "hops": 0, "payload": {"macro": name}}) }

    async fn send(bot: &TestBot, name: &str) -> Outcome { bot.node.send(&other(bot), message(name)).await.unwrap() }

    #[tokio::test]
    async fn paired_bots_send_in_both_directions_and_learn_the_result() {
        let (a, b) = (bot("Main", "", Value::Null, 0).await, bot("Second", "cloud-b", Value::Null, 0).await);
        pair(&a, &b).await;
        let peer = a.node.links().peers().remove(0);
        assert_eq!((peer.name.as_str(), peer.id.as_str()), ("Second", "cloud-b"));
        for name in ["one", "two", "three"] { assert_eq!(send(&a, name).await, Outcome::Accepted); }
        assert_eq!(send(&b, "back").await, Outcome::Accepted);
        assert_eq!(send(&a, "secret").await, Outcome::Refused("macro secret not allowed".into()));
        let received: Vec<Value> = b.received.lock().unwrap().iter().map(|message| message["id"].clone()).collect();
        assert_eq!(received, ["one", "two", "three", "secret"]);
        assert_eq!(a.received.lock().unwrap()[0]["from"], json!({"instance_id": "cloud-b", "name": "Second"}));
        assert!(a.node.links().peers()[0].online);
        let too_large = json!({"id": "big", "payload": {"macro": "x".repeat(MAX_PAYLOAD)}});
        assert!(matches!(a.node.send(&other(&a), too_large).await.unwrap(), Outcome::Refused(_)));
    }

    #[tokio::test]
    async fn a_code_works_once_and_not_on_its_own_bot() {
        let (a, b, c) = (bot("A", "", Value::Null, 0).await, bot("B", "", Value::Null, 0).await, bot("C", "", Value::Null, 0).await);
        let code = a.node.show_code(vec![Ipv4Addr::LOCALHOST]).await.unwrap();
        assert!(a.node.join(&code).await.unwrap_err().to_string().contains("from this bot"));
        for wrong in ["", "hello", CODE_PREFIX, &code[..code.len() - 9]] { assert!(b.node.join(wrong).await.is_err(), "{wrong}"); }
        b.node.join(&format!(" {code}\n")).await.unwrap();
        assert!(c.node.join(&code).await.unwrap_err().to_string().contains("used already"));
        assert_eq!((a.node.links().list.len(), c.node.links().list.len()), (1, 0));

        let code = a.node.show_code(vec![Ipv4Addr::LOCALHOST]).await.unwrap();
        a.node.links().pending.as_mut().unwrap().1 = Instant::now();
        assert!(c.node.join(&code).await.unwrap_err().to_string().contains("expired"));
        assert!(a.node.show_code(vec![Ipv4Addr::new(8, 8, 8, 8)]).await.is_err());
    }

    #[tokio::test]
    async fn an_agreed_key_pairs_once_and_an_unpaired_bot_stays_unpaired() {
        let (a, b, c) = (bot("A", "cloud-a", Value::Null, 0).await, bot("B", "cloud-b", Value::Null, 0).await, bot("C", "cloud-c", Value::Null, 0).await);
        let code = || Code { id: a.node.own_id(), addresses: vec![Ipv4Addr::LOCALHOST], port: a.port, key: [9; 32] };
        assert!(b.node.needs_pairing("cloud-a") && b.node.join_with(code()).await.is_err());
        // A code that is shown at the same time stays valid.
        let shown = a.node.show_code(vec![Ipv4Addr::LOCALHOST]).await.unwrap();
        a.node.expect([9; 32]);
        b.node.join_with(code()).await.unwrap();
        assert!(c.node.join_with(code()).await.is_err(), "used already");
        c.node.join(&shown).await.unwrap();
        settle(&b).await;
        assert!(!b.node.needs_pairing("cloud-a"));

        assert!(b.node.unpair("cloud-a").await.unwrap());
        let stored = b.saved.lock().unwrap().clone();
        let restarted = bot("B", "cloud-b", stored, 0).await;
        assert!(b.node.has_declined("cloud-a") && restarted.node.has_declined("cloud-a") && !a.node.has_declined("cloud-b"));
        // Pairing them on purpose ends that.
        b.node.join(&a.node.show_code(vec![Ipv4Addr::LOCALHOST]).await.unwrap()).await.unwrap();
        assert!(!b.node.has_declined("cloud-a"));
    }

    #[tokio::test]
    async fn forged_and_repeated_requests_are_not_run() {
        let (a, b) = (bot("A", "", Value::Null, 0).await, bot("B", "", Value::Null, 0).await);
        pair(&a, &b).await;
        let (from, to, key) = { let id = b.node.links().id.clone(); let links = a.node.links(); (links.id.clone(), id, links.list[0].bot.key) };
        let body = json!({"kind": "message", "session": b.node.session, "counter": 1000, "name": "A", "port": a.port, "message": message("once")}).to_string();
        let envelope = |key: &Key, body: &str| Envelope { from: from.clone(), to: to.clone(), body: body.into(), mac: sign(key, json!(["request", from, to, body])) };

        assert!(b.node.answer(Ipv4Addr::LOCALHOST, &envelope(&[0; 32], &body)).await.is_none());
        let mut changed = envelope(&key, &body);
        changed.body = body.replace("once", "evil");
        assert!(b.node.answer(Ipv4Addr::LOCALHOST, &changed).await.is_none());
        let mut stranger = envelope(&key, &body);
        stranger.from = "nobody".into();
        assert!(b.node.answer(Ipv4Addr::LOCALHOST, &stranger).await.is_none());
        assert!(b.received.lock().unwrap().is_empty());

        let genuine = envelope(&key, &body);
        assert_eq!(b.node.answer(Ipv4Addr::LOCALHOST, &genuine).await.unwrap().body, json!({"ok": true}).to_string());
        // Repeated from another address: neither run, nor is the address taken over.
        let again = b.node.answer(Ipv4Addr::new(10, 0, 0, 66), &genuine).await.unwrap();
        assert!(again.body.contains("retry"));
        assert_eq!((b.received.lock().unwrap().len(), b.node.links().list[0].bot.address), (1, Ipv4Addr::LOCALHOST));
        // The sender is behind now and catches up by itself.
        assert_eq!(send(&a, "next").await, Outcome::Accepted);
    }

    #[tokio::test]
    async fn pairings_survive_restarts_and_new_ports() {
        let (a, b) = (bot("A", "", Value::Null, 0).await, bot("B", "", Value::Null, 0).await);
        pair(&a, &b).await;
        assert_eq!(send(&a, "before").await, Outcome::Accepted);
        let (stored, port) = (b.saved.lock().unwrap().clone(), b.port);
        settle(&b).await;
        drop(b);
        // The same port, a new session.
        let b = bot("B", "", stored.clone(), port).await;
        assert_eq!(send(&a, "after").await, Outcome::Accepted);
        assert_eq!(b.received.lock().unwrap().len(), 1);
        settle(&b).await;
        drop(b);
        let b = bot("B2", "", stored, 0).await;
        // It says hello from its new port, that is how the other one finds it again.
        assert_eq!(send(&b, "moved").await, Outcome::Accepted);
        assert_eq!(send(&a, "found").await, Outcome::Accepted);
        let saved = a.saved.lock().unwrap().clone();
        assert_eq!((saved["bots"][0]["port"].clone(), saved["bots"][0]["name"].clone()), (json!(b.port), json!("B2")));
    }

    #[tokio::test]
    async fn an_unpaired_bot_is_refused() {
        let (a, b) = (bot("A", "", Value::Null, 0).await, bot("B", "", Value::Null, 0).await);
        pair(&a, &b).await;
        let id = other(&b);
        assert!(b.node.unpair(&id).await.unwrap());
        assert!(!b.node.unpair(&id).await.unwrap());
        assert!(matches!(send(&a, "x").await, Outcome::Unreachable(reason) if reason == UNKNOWN));
        assert_eq!(b.saved.lock().unwrap()["bots"], json!([]));
        let peer = a.node.links().peers().remove(0);
        assert_eq!((peer.online, peer.problem.as_str()), (false, UNKNOWN));
    }

    #[tokio::test]
    async fn too_many_messages_are_refused_and_a_reload_keeps_the_counter() {
        let (a, b) = (bot("A", "", Value::Null, 0).await, bot("B", "", Value::Null, 0).await);
        pair(&a, &b).await;
        for index in 0..MAX_MESSAGES { assert_eq!(send(&a, &format!("m{index}")).await, Outcome::Accepted); }
        assert_eq!(send(&a, "more").await, Outcome::Refused("too many messages".into()));
        let counter = b.node.links().list[0].counter;
        let stored = b.saved.lock().unwrap().clone();
        b.node.load(&stored);
        assert!(counter > 60 && b.node.links().list[0].counter >= counter);
    }

    #[test]
    fn only_local_addresses_are_used() {
        for local in ["192.168.1.5", "10.1.2.3", "172.20.0.1", "169.254.1.1", "100.100.1.1", "127.0.0.1"] { assert!(is_local(local.parse().unwrap()), "{local}"); }
        for public in ["8.8.8.8", "172.32.0.1", "100.128.0.1", "0.0.0.0", "255.255.255.255"] { assert!(!is_local(public.parse().unwrap()), "{public}"); }
    }
}
