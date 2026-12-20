//! Hardware change events for the webcam integration (TS WebcamHotplug): udev (cameras, USB devices such
//! as a Coral, sound cards) and the sound server (microphones appearing or disappearing). Without
//! `udevadm`, `/dev` is watched for video nodes instead.
use crate::internal::{log, runtime};
use notify::{RecursiveMode, Watcher};
use std::{process::Stdio, sync::{Arc, Mutex}, time::Duration};
use tokio::{io::{AsyncBufReadExt, BufReader}, process::Command, task::AbortHandle};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change { Devices, Audio }

const RESTART_DELAY: Duration = Duration::from_secs(5);

/// `UDEV  [1234.5678] add      /devices/.../video0 (video4linux)`
pub fn is_device_event(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("UDEV") else { return false };
    if !rest.starts_with(char::is_whitespace) { return false; }
    line.split_whitespace().skip(2).next().is_some_and(|action| matches!(action, "add" | "remove" | "bind" | "unbind"))
}

/// `Event 'new' on source #42`
pub fn is_audio_event(line: &str) -> bool { (line.contains("Event 'new' on source #") || line.contains("Event 'remove' on source #")) && line.trim_start().starts_with("Event") }

pub struct Monitor { tasks: Mutex<Vec<AbortHandle>>, watcher: Mutex<Option<notify::RecommendedWatcher>> }

impl Monitor {
    pub fn new() -> Self { Self { tasks: Mutex::new(Vec::new()), watcher: Mutex::new(None) } }

    pub fn start(self: &Arc<Self>, on_change: impl Fn(Change) + Send + Sync + 'static) {
        let on_change = Arc::new(on_change);
        let (monitor, callback) = (self.clone(), on_change.clone());
        let udev = runtime::spawn(async move { monitor.run_udev(callback).await });
        let pactl = runtime::spawn(async move { run_pactl(on_change).await });
        self.tasks.lock().unwrap_or_else(|e| e.into_inner()).extend([udev.abort_handle(), pactl.abort_handle()]);
    }

    pub fn stop(&self) {
        for task in self.tasks.lock().unwrap_or_else(|e| e.into_inner()).drain(..) { task.abort(); }
        *self.watcher.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    async fn run_udev(&self, on_change: Arc<dyn Fn(Change) + Send + Sync>) {
        loop {
            let child = Command::new("udevadm").args(["monitor", "--udev", "--subsystem-match=video4linux", "--subsystem-match=usb", "--subsystem-match=sound"])
                .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true).spawn();
            let Ok(mut child) = child else {
                log::notice("udevadm not available, watching /dev for camera changes instead");
                self.watch_dev(on_change);
                return;
            };
            if let Some(stdout) = child.stdout.take() {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await { if is_device_event(&line) { on_change(Change::Devices); } }
            }
            let _ = child.wait().await;
            tokio::time::sleep(RESTART_DELAY).await;
        }
    }

    fn watch_dev(&self, on_change: Arc<dyn Fn(Change) + Send + Sync>) {
        let watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            let Ok(event) = event else { return };
            if event.paths.iter().any(|path| path.file_name().is_some_and(|name| name.to_string_lossy().starts_with("video"))) { on_change(Change::Devices); }
        });
        match watcher {
            Ok(mut watcher) => match watcher.watch(std::path::Path::new("/dev"), RecursiveMode::NonRecursive) {
                Ok(()) => *self.watcher.lock().unwrap_or_else(|e| e.into_inner()) = Some(watcher),
                Err(error) => log::warn(&format!("webcam device watcher stopped: {error}")),
            },
            Err(error) => log::warn(&format!("webcam hotplug detection unavailable: {error}")),
        }
    }
}

async fn run_pactl(on_change: Arc<dyn Fn(Change) + Send + Sync>) {
    loop {
        let child = Command::new("pactl").arg("subscribe").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true).spawn();
        if let Ok(mut child) = child {
            if let Some(stdout) = child.stdout.take() {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await { if is_audio_event(&line) { on_change(Change::Audio); } }
            }
            let _ = child.wait().await;
        } else { return; }
        // The sound server restarted or is not up yet.
        tokio::time::sleep(RESTART_DELAY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udev_and_pactl_lines_are_told_apart() {
        assert!(is_device_event("UDEV  [1234.5678] add      /devices/pci0000:00/usb1/1-1/1-1:1.0/video4linux/video0 (video4linux)"));
        assert!(is_device_event("UDEV  [1.0] unbind   /devices/x (usb)") && is_device_event("UDEV  [1.0] remove   /devices/x (usb)"));
        assert!(!is_device_event("UDEV  [1.0] change   /devices/x (sound)") && !is_device_event("monitor will print the received events for:") && !is_device_event("UDEVX add"));
        assert!(is_audio_event("Event 'new' on source #42") && is_audio_event("Event 'remove' on source #7"));
        assert!(!is_audio_event("Event 'change' on source #42") && !is_audio_event("Event 'new' on sink #3"));
    }
}
