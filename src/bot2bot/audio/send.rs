//! Sends sound to a paired bot while there is something to send.
use super::{report, wire::{Cipher, Hello, Message, Source, Stream, Welcome, PATH}};
use crate::{bot2bot::NODE, internal::{log, runtime}, webcam::meter};
use anyhow::{anyhow, bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use std::time::{Duration, Instant};
use tokio::{net::TcpStream, sync::{mpsc, watch}, task::AbortHandle};
use tokio_tungstenite::{client_async, tungstenite::{self, Message as Packet}, WebSocketStream};

const TIMEOUT: Duration = Duration::from_secs(5);
const RETRY_DELAY: Duration = Duration::from_secs(3);
const PING_INTERVAL: Duration = Duration::from_secs(5);
/// Blocks of 10 ms that wait for the network; what does not fit is lost, late sound is worth nothing.
const MAX_WAITING: usize = 32;
/// Blocks of silence before it is a pause, in which nothing is sent.
const PAUSE_AFTER: usize = 50;
/// 10 ms of 16 bit stereo.
const MIX_BLOCK: usize = 1920;

/// A task that ends with its owner.
pub struct Task(AbortHandle);
impl Task { pub fn spawn(task: impl Future<Output = ()> + Send + 'static) -> Self { Self(runtime::spawn(task).abort_handle()) } }
impl Drop for Task { fn drop(&mut self) { self.0.abort(); } }

pub struct Sender { wanted: watch::Sender<Vec<Source>>, _task: Task }

impl Sender {
    pub fn new(bot: String) -> Self {
        let (wanted, sources) = watch::channel(Vec::new());
        Self { wanted, _task: Task::spawn(run(bot, sources)) }
    }

    pub fn set(&self, sources: Vec<Source>) { self.wanted.send_if_modified(|wanted| { let changed = *wanted != sources; *wanted = sources; changed }); }
}

async fn run(bot: String, mut wanted: watch::Receiver<Vec<Source>>) {
    loop {
        if wanted.borrow_and_update().is_empty() {
            report(&bot, |status| (status.sending, status.problem) = (false, String::new()));
            if wanted.changed().await.is_err() { return; }
            continue;
        }
        if let Err(error) = serve(&bot, &mut wanted).await {
            let problem = format!("{error:#}");
            if report(&bot, |status| (status.sending, status.problem) = (false, problem.clone())) { log::warn(&format!("bot2bot: no sound is sent to {}: {problem}", super::name(&bot))); }
            tokio::time::sleep(RETRY_DELAY).await;
        }
    }
}

type Socket = WebSocketStream<TcpStream>;
type Block = (u8, Vec<u8>);

async fn connect(bot: &str) -> Result<(Socket, Cipher)> {
    let contact = NODE.contact(bot).context("it is not paired any more")?;
    let stream = TcpStream::connect((contact.address, contact.port)).await.map_err(|_| anyhow!("not reachable at {}:{}", contact.address, contact.port))?;
    stream.set_nodelay(true)?;
    let (mut socket, _) = client_async(format!("ws://{}:{}{PATH}", contact.address, contact.port), stream).await.map_err(|error| match error {
        tungstenite::Error::Http(response) if response.status() == 404 => anyhow!("it needs an update before it can receive sound"),
        error => anyhow!("connection refused: {error}"),
    })?;
    let hello = Hello::new(&contact);
    socket.send(Packet::text(serde_json::to_string(&hello)?)).await?;
    let welcome: Welcome = match socket.next().await {
        Some(Ok(Packet::Text(text))) => serde_json::from_str(&text).context("unexpected answer")?,
        _ => bail!("it does not know this bot (any more), pair them again"),
    };
    let cipher = hello.accept(&contact, &welcome)?;
    Ok((socket, cipher))
}

/// Until there is nothing more to send or the connection is lost.
async fn serve(bot: &str, wanted: &mut watch::Receiver<Vec<Source>>) -> Result<()> {
    let (mut socket, mut cipher) = tokio::time::timeout(TIMEOUT, connect(bot)).await.map_err(|_| anyhow!("it does not answer"))??;
    let (blocks, mut captured) = mpsc::channel::<Block>(MAX_WAITING);
    let mut captures: Vec<(Stream, Task)> = Vec::new();
    let mut next_index = 0_u8;
    let mut ping = tokio::time::interval(PING_INTERVAL);
    let mut answered = Instant::now();
    wanted.mark_changed();
    loop {
        let packet = tokio::select! {
            changed = wanted.changed() => {
                changed?;
                let sources = wanted.borrow_and_update().clone();
                captures.retain(|(stream, _)| sources.contains(&stream.source));
                for source in &sources {
                    if captures.iter().any(|(stream, _)| stream.source == *source) { continue; }
                    let stream = Stream { index: next_index, source: source.clone() };
                    next_index = next_index.wrapping_add(1);
                    captures.push((stream.clone(), Task::spawn(capture(bot.to_owned(), source.clone(), Gate::new(stream.index, blocks.clone())))));
                }
                let streams: Vec<Stream> = captures.iter().map(|(stream, _)| stream.clone()).collect();
                let sealed = Packet::binary(cipher.seal(&Message::Streams(streams))?);
                if sources.is_empty() {
                    // The other bot removes the microphones when it knows that they are not sent any more.
                    let _ = tokio::time::timeout(TIMEOUT, async { socket.send(sealed).await?; socket.close(None).await }).await;
                    return Ok(());
                }
                report(bot, |status| (status.sending, status.problem) = (true, String::new()));
                sealed
            }
            Some((index, samples)) = captured.recv() => {
                if !captures.iter().any(|(stream, _)| stream.index == index) { continue; }
                Packet::binary(cipher.seal(&Message::Sound(index, &samples))?)
            }
            _ = ping.tick() => {
                if answered.elapsed() > PING_INTERVAL * 3 { bail!("connection lost"); }
                Packet::Ping(Vec::new().into())
            }
            received = socket.next() => match received {
                Some(Ok(Packet::Close(_))) | None => bail!("the other bot ended the connection"),
                Some(Ok(_)) => { answered = Instant::now(); continue; }
                Some(Err(_)) => bail!("connection lost"),
            },
        };
        tokio::time::timeout(TIMEOUT, socket.send(packet)).await.map_err(|_| anyhow!("connection lost"))?.context("connection lost")?;
    }
}

/// Passes on sound, but no long silence.
struct Gate { index: u8, blocks: mpsc::Sender<Block>, silent: usize }

impl Gate {
    fn new(index: u8, blocks: mpsc::Sender<Block>) -> Self { Self { index, blocks, silent: PAUSE_AFTER } }

    fn pass(&mut self, samples: &[u8]) {
        if samples.iter().any(|byte| *byte != 0) { self.silent = 0; } else if self.silent < PAUSE_AFTER { self.silent += 1; } else { return; }
        let samples = if self.silent == PAUSE_AFTER { Vec::new() } else { samples.to_vec() };
        let is_pause = samples.is_empty();
        // A pause that is not announced only makes the buffer of the other side longer.
        if self.blocks.try_send((self.index, samples)).is_err() && is_pause { self.silent -= 1; }
    }
}

async fn capture(bot: String, source: Source, mut gate: Gate) {
    match source {
        Source::Microphone { id, .. } => meter::sound(&id, &mut |samples| gate.pass(samples)).await,
        Source::Mix => loop {
            if let Err(error) = record(&format!("{}.monitor", crate::audio::bots::output_sink(&bot)), &mut gate).await { log::warn(&format!("bot2bot: recording the sound for {} stopped: {error}", super::name(&bot))); }
            tokio::time::sleep(RETRY_DELAY).await;
        },
    }
}

async fn record(source: &str, gate: &mut Gate) -> std::io::Result<()> {
    use tokio::io::AsyncReadExt;
    let mut child = super::sound_process("parec", source, 2)?;
    let mut sound = child.stdout.take().ok_or_else(|| std::io::Error::other("no pipe"))?;
    let mut block = vec![0; MIX_BLOCK];
    loop {
        sound.read_exact(&mut block).await?;
        gate.pass(&block);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_silence_is_announced_once_and_not_sent() {
        let (blocks, mut sent) = mpsc::channel(200);
        let mut gate = Gate::new(3, blocks);
        for _ in 0..5 { gate.pass(&[0; 4]); }
        assert!(sent.try_recv().is_err(), "nothing before the first sound");
        gate.pass(&[1, 0, 0, 0]);
        for _ in 0..PAUSE_AFTER * 2 { gate.pass(&[0; 4]); }
        gate.pass(&[2, 0, 0, 0]);
        let sent: Vec<Block> = std::iter::from_fn(|| sent.try_recv().ok()).collect();
        assert_eq!(sent.len(), 1 + PAUSE_AFTER + 1);
        assert_eq!((sent[PAUSE_AFTER].clone(), sent[PAUSE_AFTER + 1].clone()), ((3, Vec::new()), (3, vec![2, 0, 0, 0])));
    }
}
