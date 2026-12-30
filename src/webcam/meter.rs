//! Live sound levels of a microphone for the panel, before and after its filters. They come from an own small ffmpeg,
//! so they work without a running camera, and only while somebody watches. `sound` is for other bots of the streamer, which
//! get the microphones that are chosen for them (`bot2bot::audio`).
use super::{control::TAKE_COMMANDS_OFTEN, devices::AudioSource, ffmpeg, microphones::{self, Microphone}, runtime_state, tuning::Told};
use crate::internal::{log, runtime};
use axum::extract::ws::Utf8Bytes;
use serde_json::json;
use std::{collections::HashMap, io, process::Stdio, sync::{LazyLock, Mutex, MutexGuard}, time::Duration};
use tokio::{io::{AsyncReadExt, AsyncWriteExt}, process::Command, sync::watch};

const SAMPLE_RATE: usize = 16_000;
const FRAMES_PER_SECOND: usize = 20;
/// Two channels (before, after) of 16 bit.
const FRAME_BYTES: usize = SAMPLE_RATE / FRAMES_PER_SECOND * 4;
/// Silence, in dB.
const SILENCE: f64 = -90.0;
const RETRY_DELAY: Duration = Duration::from_secs(3);

type Frame = Option<Utf8Bytes>;

static FEEDS: LazyLock<Mutex<HashMap<String, watch::Sender<Frame>>>> = LazyLock::new(Default::default);
/// The settings or the connected microphones changed.
static CHANGED: LazyLock<watch::Sender<()>> = LazyLock::new(|| watch::channel(()).0);

fn feeds() -> MutexGuard<'static, HashMap<String, watch::Sender<Frame>>> { FEEDS.lock().unwrap_or_else(|error| error.into_inner()) }

pub fn microphones_changed() { CHANGED.send_replace(()); }

pub struct Subscription { id: String, frames: Option<watch::Receiver<Frame>> }

impl Subscription {
    pub async fn next(&mut self) -> Option<Utf8Bytes> {
        let frames = self.frames.as_mut()?;
        loop {
            frames.changed().await.ok()?;
            if let Some(frame) = frames.borrow_and_update().clone() { return Some(frame); }
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut feeds = feeds();
        self.frames.take();
        if feeds.get(&self.id).is_some_and(|frames| frames.receiver_count() == 0) { feeds.remove(&self.id); }
    }
}

/// `None` for an unknown microphone. All viewers of one microphone share its ffmpeg.
pub fn subscribe(id: &str) -> Option<Subscription> {
    if !runtime_state().microphones.iter().any(|microphone| microphone.id == id) { return None; }
    let mut feeds = feeds();
    let frames = feeds.entry(id.to_owned()).or_insert_with(|| {
        let (frames, _) = watch::channel(None);
        runtime::spawn(run(id.to_owned(), frames.clone()));
        frames
    });
    Some(Subscription { id: id.to_owned(), frames: Some(frames.subscribe()) })
}

fn arguments(source: &str, chain: &str) -> Vec<String> {
    let filter = format!("[0:a:0]aresample=async=1,asplit[in][mic];[mic]{chain},pan=mono|c0=0.5*c0+0.5*c1[out];[in]pan=mono|c0=0.5*c0+0.5*c1[raw];[raw][out]amerge=inputs=2[levels]");
    // Small fragments: PulseAudio otherwise delivers up to two seconds at once.
    let [option, period] = TAKE_COMMANDS_OFTEN;
    ["-hide_banner", "-loglevel", "error", option, period, "-f", "pulse", "-fragment_size", "4096", "-i", source, "-filter_complex", &filter, "-map", "[levels]",
        "-ar", &SAMPLE_RATE.to_string(), "-f", "s16le", "-flush_packets", "1", "pipe:1"].map(str::to_owned).to_vec()
}

/// Average and peak in dB of the samples before (`in`) and after (`out`) the filters.
fn levels(samples: &[u8]) -> Utf8Bytes {
    let level = |channel: usize| {
        let (mut sum, mut peak, mut count) = (0.0, 0.0_f64, 0.0);
        for pair in samples.as_chunks::<4>().0 {
            let sample = f64::from(i16::from_le_bytes([pair[channel * 2], pair[channel * 2 + 1]])) / 32768.0;
            sum += sample * sample;
            peak = peak.max(sample.abs());
            count += 1.0;
        }
        let decibels = |value: f64| ((20.0 * value.log10()).max(SILENCE) * 10.0).round() / 10.0;
        [decibels((sum / f64::max(count, 1.0)).sqrt()), decibels(peak)]
    };
    json!({"in": level(0), "out": level(1)}).to_string().into()
}

/// The microphone when it is connected; an error when it was removed.
fn current(id: &str) -> Result<Option<Microphone>, ()> {
    let state = runtime_state();
    let microphone = state.microphones.iter().find(|microphone| microphone.id == id).ok_or(())?;
    let sources: &[AudioSource] = &state.audio_sources;
    Ok(microphones::is_present(microphone, sources).then(|| microphone.clone()))
}

/// Passes the output of an ffmpeg with the filters of the microphone to `take`, in pieces of `frame_bytes`, until the
/// microphone needs another ffmpeg.
async fn read(microphone: &Microphone, changes: &mut watch::Receiver<()>, arguments: fn(&str, &str) -> Vec<String>, frame_bytes: usize, take: &mut (dyn FnMut(&[u8]) + Send)) -> io::Result<()> {
    // The delay is for the picture of the camera, the meter shows the sound as it comes in.
    let undelayed = |microphone: Microphone| Microphone { delay: 0, ..microphone };
    let mut told = Told::new([&undelayed(microphone.clone())]);
    let chain: String = told.chains().collect();
    let mut child = Command::new(ffmpeg()).args(arguments(&microphone.source, &chain)).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true).spawn()?;
    let missing = || io::Error::other("no pipe to ffmpeg");
    let (mut stdin, mut stdout) = (child.stdin.take().ok_or_else(missing)?, child.stdout.take().ok_or_else(missing)?);
    let mut samples = Vec::with_capacity(frame_bytes);
    loop {
        // Unlike `read_exact` this keeps a partly read frame when a change comes first.
        let mut rest = (&mut stdout).take((frame_bytes - samples.len()) as u64);
        tokio::select! {
            read = rest.read_buf(&mut samples) => {
                if read? == 0 { return Err(io::Error::other(format!("ffmpeg stopped ({})", child.wait().await?))); }
                if samples.len() == frame_bytes { take(&samples); samples.clear(); }
            }
            _ = changes.changed() => {
                let Ok(Some(now)) = current(&microphone.id) else { return Ok(()) };
                if (&now.source, now.noise_reduction) != (&microphone.source, microphone.noise_reduction) { return Ok(()); }
                for command in told.changes(&[undelayed(now)]) { stdin.write_all(command.as_bytes()).await?; }
            }
        }
    }
}

/// Until the microphone is removed. One that is not connected is waited for.
async fn follow(id: &str, what: &str, arguments: fn(&str, &str) -> Vec<String>, frame_bytes: usize, take: &mut (dyn FnMut(&[u8]) + Send)) {
    let mut changes = CHANGED.subscribe();
    while let Ok(microphone) = current(id) {
        let Some(microphone) = microphone else {
            if changes.changed().await.is_err() { return; }
            continue;
        };
        if let Err(error) = read(&microphone, &mut changes, arguments, frame_bytes, take).await {
            log::warn(&format!("{what} of {} stopped: {error}", microphone.name));
            tokio::time::sleep(RETRY_DELAY).await;
        }
    }
}

fn sound_arguments(source: &str, chain: &str) -> Vec<String> {
    let filter = format!("[0:a:0]aresample=async=1,{chain},pan=mono|c0=0.5*c0+0.5*c1[sound]");
    let [option, period] = TAKE_COMMANDS_OFTEN;
    ["-hide_banner", "-loglevel", "error", option, period, "-f", "pulse", "-fragment_size", "1920", "-i", source, "-filter_complex", &filter, "-map", "[sound]",
        "-ar", "48000", "-f", "s16le", "-flush_packets", "1", "pipe:1"].map(str::to_owned).to_vec()
}

/// The sound of a microphone after its volume and filters, for another bot: 16 bit, 48 kHz, one channel, 10 ms at a time.
/// Muted it is silent.
pub async fn sound(id: &str, take: &mut (dyn FnMut(&[u8]) + Send)) { follow(id, "sound", sound_arguments, 960, take).await }

async fn run(id: String, frames: watch::Sender<Frame>) {
    let mut take = |samples: &[u8]| { frames.send_replace(Some(levels(samples))); };
    let measuring = follow(&id, "sound level", arguments, FRAME_BYTES, &mut take);
    // Nobody watches any more: dropping `measuring` ends its ffmpeg.
    tokio::select! { () = measuring => {}, () = frames.closed() => {} }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_are_in_decibels_before_and_after_the_filters() {
        let samples: Vec<u8> = (0..800).flat_map(|index| { let sample: i16 = if index % 2 == 0 { 16384 } else { -16384 }; [sample.to_le_bytes(), 0i16.to_le_bytes()].concat() }).collect();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&levels(&samples)).unwrap(), json!({"in": [-6.0, -6.0], "out": [-90.0, -90.0]}));
        assert_eq!(serde_json::from_str::<serde_json::Value>(&levels(&[])).unwrap()["in"], json!([-90.0, -90.0]));
    }

    #[test]
    fn an_unknown_microphone_has_no_levels() { assert!(subscribe("not-there").is_none()); }
}
