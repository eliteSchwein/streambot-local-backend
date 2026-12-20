//! Storage usage of the config folder and what lives in it (TS SystemStorageHelper,
//! `system/storage`, `notify_system_storage_update`).
use crate::{abstracts::api::{api_error, FnApi}, config::{file::config_root, settings}, internal::runtime, server::{apis::register, registry}};
use serde_json::{json, Value};
use std::{path::{Path, PathBuf}, process::Command};

fn share(name: &str) -> PathBuf { PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/share/streambot").join(name) }

/// TS `expandPath`: `$HOME` and a leading `~`.
fn expand(input: &str) -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    let replaced = input.replacen("$HOME", &home, 1);
    PathBuf::from(match replaced.strip_prefix('~') { Some(rest) => format!("{home}{rest}"), None => replaced })
}

/// The folder music is read from (settings `music.path`).
pub fn music_path() -> PathBuf {
    let configured = settings::section("music")["path"].as_str().map(str::to_owned).unwrap_or_else(|| "$HOME/Music/Streambot".to_owned());
    expand(&configured)
}

pub fn directory_size(directory: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(directory) else { return 0 };
    entries.flatten().map(|entry| {
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => directory_size(&path),
            Ok(kind) if kind.is_file() => entry.metadata().map_or(0, |meta| meta.len()),
            _ => 0,
        }
    }).sum()
}

/// `(total, used, free, available)` of the file system `path` is on, in bytes.
fn file_system(path: &Path) -> (u64, u64, u64, u64) {
    let output = Command::new("df").args(["-B1", "-P"]).arg(path).output();
    let Some(output) = output.ok().filter(|output| output.status.success()) else { return (0, 0, 0, 0) };
    let text = String::from_utf8_lossy(&output.stdout);
    let columns: Vec<&str> = text.lines().nth(1).map(|line| line.split_whitespace().collect()).unwrap_or_default();
    let number = |index: usize| columns.get(index).and_then(|value| value.parse::<u64>().ok()).unwrap_or(0);
    let (total, used, available) = (number(1), number(2), number(3));
    (total, used, total.saturating_sub(used), available)
}

/// TS `getSystemStorageInfo`.
pub fn info() -> Value {
    let root = config_root();
    let folder = |name: &str| root.join(name);
    for name in ["assets", "assets_configs", "streambot-overlays", "macros", "channel_points", "commands", "auto_macros", "rotating_scenes"] { let _ = std::fs::create_dir_all(folder(name)); }
    let (total, used, free, available) = file_system(&root);
    json!({
        "root": root.to_string_lossy(), "used": used, "total": total, "free": free, "available": available,
        "folders": {
            "assets": directory_size(&folder("assets")), "asset_configs": directory_size(&folder("assets_configs")),
            "overlays": directory_size(&folder("streambot-overlays")), "music": directory_size(&music_path()),
            "macros": directory_size(&folder("macros")), "auto_macros": directory_size(&folder("auto_macros")),
            "channel_points": directory_size(&folder("channel_points")), "commands": directory_size(&folder("commands")),
            "rotating_scenes": directory_size(&folder("rotating_scenes")),
            "ollama": directory_size(&share("ollama")), "tts": directory_size(&share("tts")), "webcam": directory_size(&share("webcam")),
        },
    })
}

/// TS `emitSystemStorageUpdate`; the sizes are read off the async threads.
pub fn emit_update() {
    runtime::spawn(async {
        if let Ok(info) = tokio::task::spawn_blocking(info).await { registry::notify("notify_system_storage_update", info); }
    });
}

pub fn register_apis() -> Result<(), String> {
    register(FnApi::post("system/storage", "system_storage", |_| async move {
        tokio::task::spawn_blocking(info).await.unwrap_or_else(|error| api_error(format!("storage info failed: {error}")))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_expand_home() {
        let home = std::env::var("HOME").unwrap_or_default();
        assert_eq!(expand("$HOME/Music/Streambot"), PathBuf::from(format!("{home}/Music/Streambot")));
        assert_eq!(expand("~/x"), PathBuf::from(format!("{home}/x")));
        assert_eq!(expand("/srv/music"), PathBuf::from("/srv/music"));
    }

    #[test]
    fn sizes_add_up_recursively() {
        let dir = std::env::temp_dir().join(format!("sb-size-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("a")).unwrap();
        std::fs::write(dir.join("x"), [0u8; 10]).unwrap();
        std::fs::write(dir.join("a/y"), [0u8; 5]).unwrap();
        assert_eq!(directory_size(&dir), 15);
        assert_eq!(directory_size(&dir.join("missing")), 0);
        let _ = std::fs::remove_dir_all(dir);
    }
}
