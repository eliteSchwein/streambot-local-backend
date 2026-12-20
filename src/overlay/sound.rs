//! Panel sound previews (TS PlaySoundApi), routed through the alert output.
use crate::{
    abstracts::api::{FnApi, api_error},
    audio, config,
    internal::{log, runtime},
    macros::js,
    media,
    server::apis::register,
};
use serde_json::Value;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{LazyLock, Mutex},
};
use tokio::{fs, process::Command};

static PLAYING: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);

fn resolve(assets: &Path, compressed: &Path, sound: &str) -> Option<(PathBuf, PathBuf)> {
    let sound = sound.replace('\\', "/");
    let sound = sound.trim_start_matches('/');
    let (root, relative) = match sound
        .strip_prefix("compressed/")
        .or_else(|| sound.strip_prefix("compressed_assets/"))
    {
        Some(relative) => (compressed, relative),
        None => (assets, sound.strip_prefix("assets/").unwrap_or(sound)),
    };
    let file = media::resolve_in(root, relative)?;
    (file != root).then(|| (root.to_path_buf(), file))
}

fn player(configured: &str, file: &Path, sink: &str, routed: bool, volume: f64) -> Command {
    let configured = configured
        .replace("${volume}", &volume.to_string())
        .replace("${sink}", sink)
        .replace("${audio_sink}", sink)
        .replace("${audio_device}", sink);
    // Only the configured command is shell code. The request's file path stays a positional argument.
    let mut command = Command::new("sh");
    command
        .args([
            "-c",
            &format!("{configured} -af volume={volume} \"$1\""),
            "streambot-play-sound",
        ])
        .arg(file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .kill_on_drop(true);
    if routed {
        command.env("PULSE_SINK", sink).env("PIPEWIRE_NODE", sink);
    }
    command
}

async fn play(data: Value) -> Value {
    if !js::truthy(&data["sound"]) {
        return api_error("missing sound");
    }
    let alert = audio::data()["alert"].clone();
    if js::truthy(&alert["muted"]) {
        return Value::Null;
    }
    let routed = alert["pipewire_sink"] == true || alert["pipewire_sink"] == "true";
    let volume = if !data["volume"].is_null() {
        js::to_number(&data["volume"])
    } else if !routed && !alert["current_volume"].is_null() {
        js::to_number(&alert["current_volume"])
    } else {
        1.0
    };
    let volume = if volume.is_finite() { volume } else { 1.0 };
    let configured = config::try_get()
        .and_then(|config| config.section("shell"))
        .and_then(|shell| shell.get("play_command"));
    let configured = configured
        .map(String::as_str)
        .unwrap_or("ffplay -v 0 -nodisp -autoexit");
    if configured.trim().is_empty() {
        return api_error("missing play_command");
    }

    let sound = js::to_string(&data["sound"]);
    let Some((root, file)) = resolve(&media::assets_root(), &media::compressed_root(), &sound)
    else {
        return api_error("sound path must stay inside asset directory");
    };
    let (root, file) = tokio::join!(fs::canonicalize(root), fs::canonicalize(file));
    let (Ok(root), Ok(file)) = (root, file) else {
        return api_error("sound file not found");
    };
    if !file.starts_with(root) {
        return api_error("sound path must stay inside asset directory");
    }
    if !fs::metadata(&file)
        .await
        .is_ok_and(|metadata| metadata.is_file())
    {
        return api_error("sound file not found");
    }

    if !PLAYING
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(file.clone())
    {
        return api_error("sound is already playing");
    }
    let sink = audio::pulse::streambot_sink_name("alert");
    let mut command = player(configured, &file, &sink, routed, volume);
    runtime::spawn(async move {
        match command.status().await {
            Ok(status) if status.success() => {}
            Ok(status) => log::warn(&format!(
                "playing sound {} failed: {status}",
                file.display()
            )),
            Err(error) => log::warn(&format!("playing sound {} failed: {error}", file.display())),
        }
        PLAYING
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&file);
    });
    Value::Null
}

pub fn register_apis() -> Result<(), String> {
    register(FnApi::post("overlay/play_sound", "play_sound", play))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_both_compressed_aliases_and_rejects_escape() {
        let assets = Path::new("/config/assets");
        let compressed = Path::new("/config/compressed_assets");
        for path in ["/compressed/intro.mp3", "compressed_assets\\intro.mp3"] {
            assert_eq!(
                resolve(assets, compressed, path),
                Some((compressed.to_owned(), compressed.join("intro.mp3")))
            );
        }
        assert_eq!(
            resolve(assets, compressed, "/assets/nested/../intro.mp3"),
            Some((assets.to_owned(), assets.join("intro.mp3")))
        );
        assert_eq!(resolve(assets, compressed, "compressed/../intro.mp3"), None);
    }

    #[tokio::test]
    async fn preview_sends_file_as_one_argument_and_sets_sink() {
        let configured =
            r#"printf '%s\n' "$PULSE_SINK" "$PIPEWIRE_NODE" '${audio_sink}' '${volume}'"#;
        let file = Path::new("a file 'with quotes'.mp3");
        let output = player(configured, file, "streambot_alert", true, 0.25)
            .stdout(Stdio::piped())
            .output()
            .await
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "streambot_alert\nstreambot_alert\nstreambot_alert\n0.25\n-af\nvolume=0.25\na file 'with quotes'.mp3\n"
        );
    }
}
