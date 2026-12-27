//! Changes microphone volumes in a running ffmpeg, so a stream does not stop for it: ffmpeg takes filter commands on
//! its stdin, which is a FIFO here because the encoder of a blurred camera is started by the blur worker.
use super::microphones::Microphone;
use std::{fs::{File, OpenOptions}, io::{self, Write}, os::unix::{ffi::OsStrExt, fs::OpenOptionsExt}, path::{Path, PathBuf}, time::{Duration, Instant}};

/// ffmpeg answers within half a second once it runs.
pub const CONFIRM_WITHIN: Duration = Duration::from_secs(5);

pub struct Control {
    /// Open for reading too: commands wait in the FIFO until ffmpeg has started.
    file: File,
    path: PathBuf,
    /// Microphone id and what ffmpeg was told, in the order of the filters.
    gains: Vec<(String, f64)>,
    unconfirmed: usize,
    sent: Option<Instant>,
}

impl Control {
    pub fn create(path: PathBuf, gains: Vec<(String, f64)>) -> io::Result<Self> {
        let _ = std::fs::remove_file(&path);
        let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: `name` is a valid C string that lives through the call.
        if unsafe { libc::mkfifo(name.as_ptr(), 0o600) } != 0 { return Err(io::Error::last_os_error()); }
        let file = OpenOptions::new().read(true).write(true).custom_flags(libc::O_NONBLOCK).open(&path)?;
        Ok(Self { file, path, gains, unconfirmed: 0, sent: None })
    }

    pub fn gains(&self) -> impl Iterator<Item = f64> + '_ { self.gains.iter().map(|(_, gain)| *gain) }

    pub fn path(&self) -> &Path { &self.path }

    /// Sends the volumes that changed; whether there were any. A microphone that is gone is silent.
    pub fn update(&mut self, microphones: &[Microphone]) -> io::Result<bool> {
        let mut changed = false;
        for (index, (id, told)) in self.gains.iter_mut().enumerate() {
            let gain = microphones.iter().find(|microphone| &microphone.id == id).map_or(0.0, Microphone::gain);
            if *told == gain { continue; }
            self.file.write_all(format!("c{} -1 volume {gain}\n", filter_name(index)).as_bytes())?;
            *told = gain;
            self.unconfirmed += 1;
            changed = true;
        }
        if changed { self.sent = Some(Instant::now()); }
        Ok(changed)
    }

    /// Takes a line ffmpeg printed. Every filter graph answers, only the one with the microphone says 0.
    pub fn read(&mut self, line: &str) { if line.contains("Command reply for stream") && line.contains("ret:0 ") { self.unconfirmed = self.unconfirmed.saturating_sub(1); } }

    pub fn is_ignored(&self) -> bool { self.unconfirmed > 0 && self.sent.is_some_and(|sent| sent.elapsed() >= CONFIRM_WITHIN) }
}

impl Drop for Control { fn drop(&mut self) { let _ = std::fs::remove_file(&self.path); } }

/// The volume filter of the microphone at `index`.
pub fn filter_name(index: usize) -> String { format!("volume@mic{index}") }

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn only_changed_volumes_are_sent_and_need_an_answer() {
        let path = std::env::temp_dir().join(format!("streambot-mic-{}", uuid::Uuid::new_v4()));
        let mut control = Control::create(path.clone(), vec![("a".into(), 1.0), ("b".into(), 0.0)]).unwrap();
        let microphone = |id: &str, volume: i64, muted: bool| Microphone { volume, muted, ..Microphone::new(id.into(), id.into(), id.into()) };
        assert!(!control.update(&[microphone("a", 100, false), microphone("b", 100, true)]).unwrap());
        assert!(control.update(&[microphone("a", 100, true), microphone("b", 150, false)]).unwrap());
        assert!(control.update(&[microphone("b", 150, false)]).is_ok_and(|changed| !changed), "a removed microphone stays silent");
        let mut told = [0; 200];
        let length = control.file.read(&mut told).unwrap();
        assert_eq!(std::str::from_utf8(&told[..length]).unwrap(), "cvolume@mic0 -1 volume 0\ncvolume@mic1 -1 volume 1.5\n");
        assert!(!control.is_ignored(), "ffmpeg has some time to answer");
        control.sent = Instant::now().checked_sub(CONFIRM_WITHIN);
        assert!(control.is_ignored());
        control.read("Command reply for stream 1: ret:-38 res:");
        control.read("Command reply for stream 0: ret:0 res:");
        assert!(control.is_ignored(), "one of two");
        control.read("Command reply for stream 0: ret:0 res:");
        assert!(!control.is_ignored());
        drop(control);
        assert!(!path.exists());
    }
}
