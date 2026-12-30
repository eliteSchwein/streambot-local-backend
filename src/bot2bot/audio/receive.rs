//! Plays the sound that a paired bot sends.
use super::{playout::Playout, report, send::Task, wire::{Cipher, Hello, Message, Source, Stream, MAX_MESSAGE, PATH}};
use crate::{audio::bots, bot2bot::{lan::is_local, peers::RemoteMicrophone, NODE}, internal::log};
use anyhow::{anyhow, bail, Result};
use axum::{extract::{ws::{Message as Packet, WebSocket, WebSocketUpgrade}, ConnectInfo}, http::StatusCode, response::{IntoResponse, Response}, routing::get, Router};
use std::{collections::HashMap, net::{IpAddr, SocketAddr}, sync::{Arc, LazyLock, Mutex, MutexGuard}, time::Duration};

const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// The sender pings every five seconds.
const SILENT_FOR: Duration = Duration::from_secs(16);
const RETRY_DELAY: Duration = Duration::from_secs(1);

/// The connection of each bot. A new one replaces the old one.
static CONNECTIONS: LazyLock<Mutex<HashMap<String, Task>>> = LazyLock::new(Default::default);

fn connections() -> MutexGuard<'static, HashMap<String, Task>> { CONNECTIONS.lock().unwrap_or_else(|error| error.into_inner()) }

pub fn routes() -> Router { Router::new().route(PATH, get(upgrade)) }

async fn upgrade(socket: WebSocketUpgrade, ConnectInfo(source): ConnectInfo<SocketAddr>) -> Response {
    let is_known = matches!(source.ip().to_canonical(), IpAddr::V4(address) if is_local(address));
    if !is_known { return StatusCode::FORBIDDEN.into_response(); }
    socket.max_message_size(MAX_MESSAGE).on_upgrade(accept)
}

async fn accept(mut socket: WebSocket) {
    // A stranger gets no answer.
    let Ok(Some((bot, cipher))) = tokio::time::timeout(HELLO_TIMEOUT, greet(&mut socket)).await else { return };
    let task = Task::spawn({
        let bot = bot.clone();
        async move {
            let result = play(&bot, socket, cipher).await;
            report(&bot, |status| status.receiving.clear());
            if let Err(error) = result { log::regular(&format!("bot2bot: the sound from {} ended: {error:#}", super::name(&bot))); }
        }
    });
    connections().insert(bot, task);
}

async fn greet(socket: &mut WebSocket) -> Option<(String, Cipher)> {
    let Some(Ok(Packet::Text(text))) = socket.recv().await else { return None };
    let hello: Hello = serde_json::from_str(&text).ok()?;
    let contact = NODE.contact(hello.from()).filter(|contact| hello.is_valid(contact))?;
    let refusal = if super::is_refused(&contact.id) { "it is set to not accept sound from this bot" } else { "" };
    let (welcome, cipher) = hello.welcome(&contact, refusal);
    socket.send(Packet::text(serde_json::to_string(&welcome).ok()?)).await.ok()?;
    refusal.is_empty().then_some(())?;
    Some((contact.id, cipher.ok()?))
}

/// Ends the connections of bots that may not send any more.
pub fn keep(allowed: impl Fn(&str) -> bool) {
    connections().retain(|bot, _| {
        let keep = allowed(bot);
        if !keep { report(bot, |status| status.receiving.clear()); }
        keep
    });
}

struct Player { buffer: Arc<Mutex<Playout>>, _task: Task }

impl Player {
    fn new(sink: String, channels: usize) -> Self {
        let buffer = Arc::new(Mutex::new(Playout::new(channels)));
        Self { _task: Task::spawn(feed(sink, channels, buffer.clone())), buffer }
    }

    fn push(&self, samples: &[u8]) { self.buffer.lock().unwrap_or_else(|error| error.into_inner()).push(samples); }
}

async fn play(bot: &str, mut socket: WebSocket, mut cipher: Cipher) -> Result<()> {
    let mut players: Vec<(Stream, Player)> = Vec::new();
    loop {
        let packet = tokio::time::timeout(SILENT_FOR, socket.recv()).await.map_err(|_| anyhow!("connection lost"))?;
        let mut data: Vec<u8> = match packet {
            Some(Ok(Packet::Binary(data))) => data.into(),
            Some(Ok(Packet::Ping(_) | Packet::Pong(_))) => continue,
            Some(Ok(Packet::Close(_))) | None => return Ok(()),
            Some(Ok(Packet::Text(_))) => bail!("unexpected message"),
            Some(Err(_)) => bail!("connection lost"),
        };
        match cipher.open(&mut data)? {
            Message::Sound(index, samples) => if let Some((_, player)) = players.iter().find(|(stream, _)| stream.index == index) { player.push(samples); },
            Message::Streams(streams) => {
                players.retain(|(stream, _)| streams.contains(stream));
                if let Err(error) = prepare(bot, &streams).await { log::warn(&format!("bot2bot: {error}")); }
                for stream in &streams {
                    if players.iter().any(|(known, _)| known == stream) { continue; }
                    let sink = match &stream.source { Source::Mix => crate::audio::pulse::streambot_sink_name(&bots::interface(bot)), Source::Microphone { id, .. } => bots::microphone_sink(bot, id) };
                    players.push((stream.clone(), Player::new(sink, stream.source.channels())));
                }
                report(bot, |status| status.receiving = streams.iter().map(|stream| stream.source.clone()).collect());
            }
        }
    }
}

/// The interface and the recording devices for what the bot sends. They stay while it is offline, so a program that uses
/// one finds it again.
async fn prepare(bot: &str, streams: &[Stream]) -> Result<(), String> {
    let microphones = streams.iter().filter_map(|stream| match &stream.source { Source::Microphone { id, name } => Some(RemoteMicrophone { id: id.clone(), name: name.clone() }), Source::Mix => None }).collect();
    super::remember_microphones(bot, microphones).await?;
    super::sync_devices().await?;
    if streams.iter().any(|stream| stream.source == Source::Mix) { bots::add_interface(bot, &super::name(bot)).await; }
    Ok(())
}

/// Plays the buffer. The sound server sets the pace: it takes a block whenever it has played one.
async fn feed(sink: String, channels: usize, buffer: Arc<Mutex<Playout>>) {
    use tokio::io::AsyncWriteExt;
    loop {
        let result = async {
            let mut child = super::sound_process("pacat", &sink, channels)?;
            let mut output = child.stdin.take().ok_or_else(|| std::io::Error::other("no pipe"))?;
            loop {
                let block = buffer.lock().unwrap_or_else(|error| error.into_inner()).block();
                output.write_all(&block).await?;
            }
            #[allow(unreachable_code)] // Gives the block its type.
            Ok::<(), std::io::Error>(())
        }.await;
        if let Err(error) = result { log::warn(&format!("bot2bot: playing on {sink} stopped: {error}")); }
        tokio::time::sleep(RETRY_DELAY).await;
    }
}
