//! PulseAudio / PipeWire access through `pactl` (TS AudioHelper `runCommand`). Every call goes
//! through one replaceable runner, so tests never talk to the sound server of the machine.
use regex::Regex;
use serde_json::{json, Map, Value};
use std::{future::Future, pin::Pin, sync::{Arc, LazyLock, RwLock}};

pub type RunFuture = Pin<Box<dyn Future<Output = Result<String, String>> + Send>>;
pub type Runner = Arc<dyn Fn(Vec<String>) -> RunFuture + Send + Sync>;

#[cfg(not(test))]
pub(super) fn command() -> tokio::process::Command {
    let mut command = tokio::process::Command::new("pactl");
    // Our parsers depend on the English headings and subscription event names.
    command.env("LC_ALL", "C").stdin(std::process::Stdio::null());
    command
}

#[cfg(not(test))]
fn process_runner() -> Runner {
    Arc::new(|args: Vec<String>| Box::pin(async move {
        let output = command().args(&args).output().await.map_err(|error| format!("pactl {}: {error}", args.join(" ")))?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        if output.status.success() {
            if !stderr.trim().is_empty() { crate::internal::log::warn(&format!("pactl {}: {}", args.join(" "), stderr.trim())); }
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(format!("pactl {} failed ({}): {}", args.join(" "), output.status, stderr.trim()))
        }
    }))
}

#[cfg(test)]
fn default_runner() -> Runner { Arc::new(|_| Box::pin(async { Err("pactl is disabled in tests".to_owned()) })) }
#[cfg(not(test))]
fn default_runner() -> Runner { process_runner() }

static RUNNER: LazyLock<RwLock<Runner>> = LazyLock::new(|| RwLock::new(default_runner()));

/// Replaces the runner (tests only). `None` restores the default.
#[cfg(test)]
pub fn set_runner(runner: Option<Runner>) { *RUNNER.write().unwrap() = runner.unwrap_or_else(default_runner); }

/// Runs `pactl <args>` and returns its stdout.
pub async fn run(args: &[&str]) -> Result<String, String> {
    let runner = RUNNER.read().unwrap_or_else(|e| e.into_inner()).clone();
    runner(args.iter().map(|arg| (*arg).to_owned()).collect()).await
}

/// Like `run` for arguments that are built at runtime.
pub async fn run_owned(args: &[String]) -> Result<String, String> {
    let runner = RUNNER.read().unwrap_or_else(|e| e.into_inner()).clone();
    runner(args.to_vec()).await
}

pub fn streambot_sink_name(config_name: &str) -> String { format!("streambot_{config_name}") }

/// TS `isStreambotAudioSink`.
pub fn is_streambot_sink(name: &str, description: Option<&str>) -> bool {
    name.starts_with("streambot_") || description.unwrap_or_default().starts_with("streambot_")
}

/// TS `pactl get-default-sink`, then `pactl info`.
pub async fn default_sink_name() -> Option<String> {
    if let Ok(output) = run(&["get-default-sink"]).await {
        let name = output.trim();
        if !name.is_empty() { return Some(name.to_owned()); }
    }
    let info = run(&["info"]).await.ok()?;
    Regex::new(r"Default Sink:\s*(.+)").ok()?.captures(&info).map(|found| found[1].trim().to_owned())
}

/// The blocks of `pactl list sinks` / `sink-inputs` after the given header (first line = the id).
pub fn blocks<'a>(output: &'a str, header: &str) -> Vec<&'a str> { output.split(header).skip(1).collect() }

fn capture(block: &str, pattern: &str) -> Option<String> {
    Regex::new(pattern).ok()?.captures(block).map(|found| found[1].trim().to_owned())
}

/// Percent of the first `Volume:` line of a block as 0..1.
pub fn block_volume(block: &str) -> Option<f64> {
    capture(block, r"\n\s*Volume:.*?(\d+)%").and_then(|percent| percent.parse::<f64>().ok()).map(|percent| percent / 100.0)
}

pub fn block_muted(block: &str) -> bool { capture(block, r"\n\s*Mute:\s*(yes|no)").as_deref() == Some("yes") }

/// TS `parsePactlSinkDetails`: `name -> {description, state, muted, volume}`.
pub fn parse_sink_details(output: &str) -> Map<String, Value> {
    let mut result = Map::new();
    for block in blocks(output, "Sink #") {
        let Some(name) = capture(block, r"\n\s*Name:\s*(.+)") else { continue };
        result.insert(name, json!({
            "description": capture(block, r"\n\s*Description:\s*(.+)"),
            "state": capture(block, r"\n\s*State:\s*(.+)"),
            "muted": block_muted(block),
            "volume": block_volume(block).map_or(Value::Null, crate::macros::js::number),
        }));
    }
    result
}

/// `(id, name, driver, format)` of every line of `pactl list sinks short`.
pub fn parse_short_sinks(output: &str) -> Vec<(String, String, Option<String>, Option<String>)> {
    output.lines().filter(|line| !line.trim().is_empty()).map(|line| {
        let parts: Vec<&str> = line.split_whitespace().collect();
        let rest = parts.iter().skip(3).copied().collect::<Vec<_>>().join(" ");
        (parts[0].to_owned(), parts.get(1).copied().unwrap_or_default().to_owned(), parts.get(2).map(|d| (*d).to_owned()), (!rest.is_empty()).then_some(rest))
    }).collect()
}

/// `pactl set-sink-volume` in percent.
pub async fn set_sink_volume(name: &str, volume: f64) -> Result<(), String> {
    run(&["set-sink-volume", name, &format!("{}%", (volume * 100.0).round() as i64)]).await.map(|_| ())
}

pub async fn set_sink_mute(name: &str, muted: bool) -> Result<(), String> {
    run(&["set-sink-mute", name, if muted { "1" } else { "0" }]).await.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SINKS: &str = "Sink #1\n\tState: RUNNING\n\tName: alsa_output.pci\n\tDescription: Speakers\n\tMute: no\n\tVolume: front-left: 42000 /  64% / -11.9 dB,   front-right: 42000 /  64% / -11.9 dB\n\tBase Volume: 65536 / 100%\n\nSink #2\n\tState: SUSPENDED\n\tName: streambot_alert\n\tDescription: streambot_alert\n\tMute: yes\n\tVolume: front-left: 0 /   0% / -inf dB\n";

    #[test]
    fn sink_details_are_parsed() {
        let details = parse_sink_details(SINKS);
        assert_eq!(details["alsa_output.pci"], json!({"description": "Speakers", "state": "RUNNING", "muted": false, "volume": 0.64}));
        assert_eq!((details["streambot_alert"]["muted"].clone(), details["streambot_alert"]["volume"].clone()), (json!(true), json!(0)));
    }

    #[test]
    fn short_sinks_are_split() {
        let sinks = parse_short_sinks("1\talsa_output.pci\tPipeWire\ts32le 2ch 48000Hz\tRUNNING\n\n2\tx\n");
        assert_eq!(sinks[0], ("1".into(), "alsa_output.pci".into(), Some("PipeWire".into()), Some("s32le 2ch 48000Hz RUNNING".into())));
        assert_eq!(sinks[1], ("2".into(), "x".into(), None, None));
    }

    #[test]
    fn streambot_sinks_are_recognized() {
        assert!(is_streambot_sink("streambot_music", None) && is_streambot_sink("x", Some("streambot_x")) && !is_streambot_sink("alsa", Some("Speakers")));
    }

    #[tokio::test]
    async fn the_default_runner_never_reaches_the_sound_server() {
        let _serial = crate::audio::test_support::SERIAL.lock().await;
        let result = run(&["info"]).await;
        assert!(result.is_err());
    }
}
