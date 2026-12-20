//! Local, per-target CAVA feeds for the overlay and music preview.
use crate::{
    audio::pulse::streambot_sink_name,
    config::settings,
    internal::{log, runtime},
    macros::js,
};
use axum::extract::ws::Utf8Bytes;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    io,
    process::Stdio,
    sync::{LazyLock, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
    sync::watch,
};

const DEFAULT_BARS: u32 = 36;
const DEFAULT_FRAMERATE: u32 = 60;
const RETRY_DELAY: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    bars: u32,
    framerate: u32,
    source: &'static str,
    channels: &'static str,
    general: BTreeMap<String, String>,
}

/// Accept the old monitor names stored by the TypeScript backend.
pub fn source(value: &Value) -> &'static str {
    let source = value
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match source.as_str() {
        name if name.contains("tts") => "tts",
        name if name.contains("alert") => "alert",
        _ => "music",
    }
}

fn positive_integer(value: &Value, fallback: u32) -> u32 {
    let value = js::to_number(value).trunc();
    if value.is_finite() && value >= 1.0 && value <= f64::from(u32::MAX) {
        value as u32
    } else {
        fallback
    }
}

fn enabled(value: &Value) -> bool {
    match value {
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "false" | "0" | "no" | "off" | "disabled" | "disable"
        ),
        _ => true,
    }
}

fn target_name(name: &str) -> &str {
    let name = name.trim();
    let normalized = name
        .get(..4)
        .filter(|prefix| prefix.eq_ignore_ascii_case("cava"))
        .map_or(name, |_| name[4..].trim());
    if normalized.is_empty() {
        "default"
    } else {
        normalized
    }
}

fn targets(settings: &Value) -> HashMap<String, Option<Target>> {
    let common = Target {
        bars: positive_integer(&settings["bars"], DEFAULT_BARS).min(512),
        framerate: positive_integer(&settings["framerate"], DEFAULT_FRAMERATE),
        source: source(&settings["source"]),
        channels: if settings["output"]["channels"]
            .as_str()
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("stereo"))
        {
            "stereo"
        } else {
            "mono"
        },
        general: BTreeMap::new(),
    };
    let preview = Target {
        bars: 5,
        framerate: 30,
        source: "music",
        ..common.clone()
    };
    let mut targets = HashMap::from([
        ("default".into(), Some(common.clone())),
        ("music_preview".into(), Some(preview)),
    ]);
    for (name, value) in settings["targets"].as_object().into_iter().flatten() {
        if name.trim().is_empty() {
            continue;
        }
        let name = target_name(name).to_owned();
        if !enabled(&value["enabled"]) {
            targets.insert(name, None);
            continue;
        }
        let general = value
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(key, value)| {
                let key = key.trim();
                // Keep general options from existing configs while preventing INI section/line injection.
                if key.is_empty()
                    || !key
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                    || matches!(
                        key,
                        "bars"
                            | "framerate"
                            | "source"
                            | "enabled"
                            | "name"
                            | "_name"
                            | "section"
                            | "_section"
                            | "config_name"
                            | "configName"
                    )
                {
                    return None;
                }
                let value = match value {
                    Value::Bool(flag) => u8::from(*flag).to_string(),
                    Value::Number(number) => number.to_string(),
                    Value::String(text)
                        if !text.contains(['\n', '\r', '\0']) && !text.trim().is_empty() =>
                    {
                        text.trim().to_owned()
                    }
                    _ => return None,
                };
                Some((key.to_owned(), value))
            })
            .collect();
        targets.insert(
            name,
            Some(Target {
                bars: positive_integer(&value["bars"], common.bars).min(512),
                framerate: positive_integer(&value["framerate"], common.framerate),
                source: value
                    .get("source")
                    .filter(|v| !v.is_null())
                    .map_or(common.source, source),
                general,
                ..common.clone()
            }),
        );
    }
    targets
}

impl Target {
    fn config(&self) -> String {
        let mut config = format!(
            "[general]\nbars = {}\nframerate = {}\n",
            self.bars, self.framerate
        );
        for (key, value) in &self.general {
            config.push_str(&format!("{key} = {value}\n"));
        }
        config.push_str(&format!("\n[input]\nmethod = pulse\nsource = {}.monitor\n\n[output]\nmethod = raw\nraw_target = /dev/stdout\ndata_format = ascii\nascii_max_range = 100\nchannels = {}\n", streambot_sink_name(self.source), self.channels));
        config
    }

    fn message(&self, name: &str, raw: &str) -> Utf8Bytes {
        json!({
            "jsonrpc": "2.0", "method": "notify_music_cava", "id": rand::random_range(0..10_000),
            "params": {"target": name, "bars": self.bars, "framerate": self.framerate, "source": self.source, "raw": format!("{raw}\n")},
        }).to_string().into()
    }
}

type Frame = Option<Utf8Bytes>;

struct Feed {
    config: watch::Sender<Option<Target>>,
    frames: watch::Sender<Frame>,
}

static FEEDS: LazyLock<Mutex<HashMap<String, Feed>>> = LazyLock::new(Default::default);

pub struct Subscription {
    name: String,
    frames: Option<watch::Receiver<Frame>>,
}

impl Subscription {
    pub async fn next(&mut self) -> Option<Utf8Bytes> {
        let frames = self.frames.as_mut()?;
        loop {
            frames.changed().await.ok()?;
            if let Some(frame) = frames.borrow_and_update().clone() {
                return Some(frame);
            }
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut feeds = FEEDS.lock().unwrap_or_else(|error| error.into_inner());
        self.frames.take();
        if feeds
            .get(&self.name)
            .is_some_and(|feed| feed.frames.receiver_count() == 0)
        {
            feeds.remove(&self.name);
        }
    }
}

pub fn subscribe(name: String) -> Option<Subscription> {
    let mut feeds = FEEDS.lock().unwrap_or_else(|error| error.into_inner());
    let config = targets(&settings::section("cava")).remove(&name)?;
    let feed = feeds.entry(name.clone()).or_insert_with(|| {
        let (config, updates) = watch::channel(config);
        let (frames, _) = watch::channel(None);
        runtime::spawn(run(name.clone(), updates, frames.clone()));
        Feed { config, frames }
    });
    let mut frames = feed.frames.subscribe();
    frames.mark_changed();
    Some(Subscription {
        name,
        frames: Some(frames),
    })
}

pub fn init() {
    settings::subscribe(|previous, next| {
        if previous["cava"] == next["cava"] {
            return;
        }
        let feeds = FEEDS.lock().unwrap_or_else(|error| error.into_inner());
        let mut targets = targets(&settings::section("cava"));
        for (name, feed) in feeds.iter() {
            let target = targets.remove(name).flatten();
            feed.config.send_if_modified(|previous| {
                if *previous == target {
                    return false;
                }
                feed.frames.send_replace(None);
                *previous = target;
                true
            });
        }
    });
}

fn frame(line: &str) -> Option<&str> {
    // CAVA can prefix its first output with an OSC terminal title ending at BEL.
    let raw = line.rsplit('\x07').next()?.trim();
    let samples = raw.strip_suffix(';').unwrap_or(raw);
    samples
        .split(';')
        .all(|sample| !sample.is_empty() && sample.bytes().all(|ch| ch.is_ascii_digit()))
        .then_some(raw)
}

async fn read_frames(
    child: &mut Child,
    target: &Target,
    name: &str,
    frames: &watch::Sender<Frame>,
) -> io::Result<String> {
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("CAVA stdin is unavailable"))?;
    stdin.write_all(target.config().as_bytes()).await?;
    drop(stdin);
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("CAVA stdout is unavailable"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("CAVA stderr is unavailable"))?;
    let read = async {
        let mut lines = BufReader::new(stdout).lines();
        let mut last = String::new();
        while let Some(line) = lines.next_line().await? {
            if let Some(raw) = frame(&line).filter(|raw| *raw != last) {
                last.clear();
                last.push_str(raw);
                frames.send_replace(Some(target.message(name, raw)));
            }
        }
        Ok::<(), io::Error>(())
    };
    let mut details = Vec::new();
    tokio::try_join!(read, async {
        stderr
            .take(8192)
            .read_to_end(&mut details)
            .await
            .map(|_| ())
    })?;
    let status = child.wait().await?;
    let details = String::from_utf8_lossy(&details);
    Ok(format!("{status} {}", details.trim()).trim_end().to_owned())
}

async fn run(
    name: String,
    mut updates: watch::Receiver<Option<Target>>,
    frames: watch::Sender<Frame>,
) {
    loop {
        let target = updates.borrow_and_update().clone();
        let Some(target) = target else {
            if updates.changed().await.is_err() {
                break;
            }
            continue;
        };
        let stopped = match Command::new("cava")
            .args(["-p", "/dev/stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(mut child) => tokio::select! {
                changed = updates.changed() => {
                    let _ = child.kill().await;
                    frames.send_replace(None);
                    if changed.is_err() { break; }
                    continue;
                }
                result = read_frames(&mut child, &target, &name, &frames) => result.unwrap_or_else(|error| error.to_string()),
            },
            Err(error) => format!("could not start cava: {error}"),
        };
        frames.send_replace(None);
        log::warn(&format!("CAVA feed {name} stopped: {stopped}"));
        tokio::select! {
            changed = updates.changed() => if changed.is_err() { break; },
            _ = tokio::time::sleep(RETRY_DELAY) => {},
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_match_overlay_and_preview_settings() {
        let configs = targets(
            &json!({"bars": 36, "framerate": 60, "source": "streambot_alert.monitor", "output": {"channels": "stereo"},
            "targets": {"cava jukebox": {"bars": 63, "source": "tts", "autosens": false, "bad\nline": 1}, "default": {"enabled": "off"}}}),
        );
        assert_eq!(configs["default"], None);
        let preview = configs["music_preview"].as_ref().unwrap();
        assert_eq!(
            (preview.bars, preview.framerate, preview.source),
            (5, 30, "music")
        );
        let jukebox = configs["jukebox"].as_ref().unwrap();
        assert_eq!(
            (
                jukebox.bars,
                jukebox.framerate,
                jukebox.source,
                jukebox.channels
            ),
            (63, 60, "tts", "stereo")
        );
        let config = jukebox.config();
        assert!(config.contains("source = streambot_tts.monitor\n"));
        assert!(config.contains("autosens = 0\n"));
        assert!(!config.contains("bad"));
    }

    #[test]
    fn ascii_frames_exclude_terminal_messages() {
        assert_eq!(frame("\x1b]0;cava\x070;50;100;\r"), Some("0;50;100;"));
        assert_eq!(frame("5;"), Some("5;"));
        assert_eq!(frame("0;;1;"), None);
        assert_eq!(frame("source not available"), None);
    }
}
