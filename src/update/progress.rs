//! Progress of the running updates (TS UpdateProgress): percentages of git, apt and the install scripts.
use super::runner::{run_streaming, LineCallback};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::{Arc, LazyLock, Mutex};

/// One progress report; unset fields are left out of the JSON.
#[derive(Clone, Default, Debug, PartialEq)]
pub struct Progress {
    pub stage: &'static str,
    /// Overall progress of the update (0-100); `None` = indeterminate.
    pub percent: Option<f64>,
    pub package: Option<String>,
    pub package_index: Option<usize>,
    pub package_total: Option<usize>,
    pub package_percent: Option<f64>,
    pub message: Option<String>,
}

impl Progress {
    pub fn stage(stage: &'static str) -> Self { Self { stage, ..Self::default() } }
    pub fn percent(mut self, percent: f64) -> Self { self.percent = Some(percent); self }
    pub fn message(mut self, message: impl Into<String>) -> Self { self.message = Some(message.into()); self }

    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("stage".into(), json!(self.stage));
        if let Some(percent) = self.percent { map.insert("percent".into(), crate::macros::js::number(percent)); }
        if let Some(package) = &self.package { map.insert("package".into(), json!(package)); }
        if let Some(index) = self.package_index { map.insert("package_index".into(), json!(index)); }
        if let Some(total) = self.package_total { map.insert("package_total".into(), json!(total)); }
        if let Some(percent) = self.package_percent { map.insert("package_percent".into(), crate::macros::js::number(percent)); }
        if let Some(message) = &self.message { map.insert("message".into(), json!(message)); }
        Value::Object(map)
    }
}

pub type ProgressCallback = Arc<dyn Fn(Progress) + Send + Sync>;

fn clamp_percent(value: f64) -> f64 { if value.is_finite() { (value.clamp(0.0, 100.0) * 10.0).round() / 10.0 } else { 0.0 } }

/// Maps a percentage of a sub step into a range of the overall progress (TS `scalePercent`).
pub fn scale_percent(percent: f64, from: f64, to: f64) -> f64 { clamp_percent(from + (to - from) * (clamp_percent(percent) / 100.0)) }

/// The first percentage of a progress line, e.g. curl's `###  45.3%` (TS `parsePercent`).
pub fn parse_percent(line: &str) -> Option<f64> {
    static PATTERN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\d{1,3}(?:[.,]\d+)?)\s*%").expect("static pattern"));
    let value: f64 = PATTERN.captures(line)?[1].replace(',', ".").parse().ok()?;
    (value.is_finite() && value <= 100.0).then_some(value)
}

/// Runs one of the bundled install scripts (ollama/piper) (TS `runInstallScriptWithProgress`): its
/// "Downloading..." / "Extracting..." / "... installed in ..." lines and curl's meter map into 0..`to`.
pub async fn run_install_script(script: &str, to: f64, on_progress: ProgressCallback) -> Result<(), String> {
    let extract_at = scale_percent(85.0, 0.0, to);
    on_progress(Progress::stage("preparing").percent(0.0));
    let stage = Arc::new(Mutex::new("preparing"));
    let callback: LineCallback = Arc::new(move |line, stderr| {
        let lower = line.to_lowercase();
        let mut stage = stage.lock().unwrap_or_else(|e| e.into_inner());
        if lower.starts_with("downloading") { *stage = "downloading"; on_progress(Progress::stage("downloading").percent(0.0).message(line)); return; }
        if lower.starts_with("extracting") { *stage = "extracting"; on_progress(Progress::stage("extracting").percent(extract_at).message(line)); return; }
        if lower.contains("installed in") { on_progress(Progress::stage("installing").percent(to).message(line)); return; }
        if *stage == "downloading" && stderr {
            if let Some(percent) = parse_percent(line) {
                on_progress(Progress { stage: "downloading", percent: Some(scale_percent(percent, 0.0, extract_at)), package_percent: Some(percent), ..Progress::default() });
            }
        }
    });
    run_streaming("bash", &[script], None, &[], callback).await.map(|_| ())
}

// --- apt -------------------------------------------------------------------------------------------------

/// Download share of the overall apt progress; dpkg gets the rest.
const APT_DOWNLOAD_WEIGHT: f64 = 40.0;

fn apt_package_percent(message: &str) -> Option<f64> {
    let message = message.to_lowercase();
    if message.starts_with("installed") || message.starts_with("removed") { Some(100.0) }
    else if message.starts_with("configuring") { Some(80.0) }
    else if message.starts_with("preparing to configure") { Some(60.0) }
    else if message.starts_with("unpacking") { Some(35.0) }
    else if message.starts_with("preparing") { Some(10.0) }
    else { None }
}

/// Parser of `apt-get -o APT::Status-Fd=1` lines (TS `createAptProgressTracker`).
pub struct AptTracker {
    expected: usize,
    seen: Vec<String>,
    download_percent: f64,
}

impl AptTracker {
    pub fn new(expected: usize) -> Self { Self { expected, seen: Vec::new(), download_percent: 0.0 } }

    /// The arguments that make apt report machine readable progress. Apt keeps its default pty, so
    /// dpkg gets its own stdout (maintainer scripts fail on a closed one).
    pub fn args() -> [&'static str; 2] { ["-o", "APT::Status-Fd=1"] }

    /// Status messages are matched in English.
    pub fn env() -> [(&'static str, &'static str); 2] { [("LC_ALL", "C"), ("LANG", "C")] }

    fn total(&self) -> usize { self.expected.max(self.seen.len()).max(1) }

    pub fn on_line(&mut self, line: &str) -> Option<Progress> {
        // dlstatus:<n>:<percent>:<message> / pmstatus:<package>:<percent>:<message>. The second field can
        // hold colons (multiarch "libc6:amd64"), so the numeric percent field is the anchor.
        static PATTERN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(dlstatus|pmstatus|pmerror|pmconffile):(.*?):(\d+(?:\.\d+)?):(.*)$").expect("static pattern"));
        let found = PATTERN.captures(line)?;
        let (kind, field, percent, message) = (&found[1], &found[2], found[3].parse::<f64>().unwrap_or(f64::NAN), found[4].trim().to_owned());

        if kind == "dlstatus" {
            if percent.is_finite() { self.download_percent = percent; }
            return Some(Progress { stage: "downloading", percent: Some(scale_percent(self.download_percent, 0.0, APT_DOWNLOAD_WEIGHT)), package_total: Some(self.total()), message: Some(message), ..Progress::default() });
        }
        if kind != "pmstatus" { return None; }

        let package = field.trim().split(':').next().unwrap_or_default().to_owned();
        if package.is_empty() || package.starts_with("dpkg-exec") {
            return Some(Progress { stage: "configuring", percent: Some(scale_percent(percent, APT_DOWNLOAD_WEIGHT, 100.0)), package_total: Some(self.total()), message: Some(message), ..Progress::default() });
        }
        if !self.seen.contains(&package) { self.seen.push(package.clone()); }
        let lower = message.to_lowercase();
        let configuring = lower.contains("configur") || lower.contains("installed");
        Some(Progress {
            stage: if configuring { "configuring" } else { "installing" }, percent: Some(scale_percent(percent, APT_DOWNLOAD_WEIGHT, 100.0)),
            package_index: self.seen.iter().position(|known| *known == package).map(|index| index + 1), package: Some(package), package_total: Some(self.total()),
            package_percent: apt_package_percent(&message), message: Some(message),
        })
    }
}

// --- git -------------------------------------------------------------------------------------------------

/// `git pull --progress` output as a 0-100 percentage of the pull (TS `parseGitProgress`).
pub fn parse_git_progress(line: &str) -> Option<(f64, String)> {
    static PHASES: LazyLock<Vec<(Regex, f64, f64)>> = LazyLock::new(|| [
        (r"(?i)^(remote: )?(enumerating|counting) objects", 0.0, 5.0), (r"(?i)^(remote: )?compressing objects", 5.0, 15.0), (r"(?i)^receiving objects", 15.0, 80.0),
        (r"(?i)^resolving deltas", 80.0, 95.0), (r"(?i)^(updating files|checking out files)", 95.0, 100.0),
    ].into_iter().map(|(pattern, from, to)| (Regex::new(pattern).expect("static pattern"), from, to)).collect());
    static DONE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i),\s*done\.?$").expect("static pattern"));
    let (_, from, to) = PHASES.iter().find(|(pattern, ..)| pattern.is_match(line))?;
    Some((scale_percent(parse_percent(line).unwrap_or(0.0), *from, *to), DONE.replace(line, "").trim().to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentages_are_scaled_into_ranges() {
        assert_eq!(scale_percent(50.0, 0.0, 40.0), 20.0);
        assert_eq!(scale_percent(150.0, 40.0, 100.0), 100.0);
        assert_eq!(scale_percent(f64::NAN, 10.0, 20.0), 10.0);
        assert_eq!((parse_percent("######  45,3%"), parse_percent("no meter"), parse_percent("250%")), (Some(45.3), None, None));
    }

    #[test]
    fn git_output_becomes_pull_progress() {
        assert_eq!(parse_git_progress("Receiving objects:  50% (5/10), 1.2 KiB | 1 MiB/s, done."), Some((47.5, "Receiving objects:  50% (5/10), 1.2 KiB | 1 MiB/s".into())));
        assert_eq!(parse_git_progress("remote: Counting objects: 100% (3/3), done.").map(|(percent, _)| percent), Some(5.0));
        assert_eq!(parse_git_progress("Already up to date."), None);
    }

    #[test]
    fn apt_status_lines_become_progress() {
        let mut tracker = AptTracker::new(2);
        assert_eq!(tracker.on_line("dlstatus:1:50.0:Downloading"), Some(Progress { stage: "downloading", percent: Some(20.0), package_total: Some(2), message: Some("Downloading".into()), ..Progress::default() }));
        let unpacking = tracker.on_line("pmstatus:libc6:amd64:30.0:Unpacking libc6 (2.40)").unwrap();
        assert_eq!((unpacking.stage, unpacking.package.as_deref(), unpacking.package_index, unpacking.package_percent, unpacking.percent), ("installing", Some("libc6"), Some(1), Some(35.0), Some(58.0)));
        let configuring = tracker.on_line("pmstatus:foo:90.0:Configuring foo").unwrap();
        assert_eq!((configuring.stage, configuring.package_index), ("configuring", Some(2)));
        assert_eq!(tracker.on_line("pmstatus:dpkg-exec:10:Running dpkg").unwrap().stage, "configuring");
        assert_eq!((tracker.on_line("pmerror:x:1:boom"), tracker.on_line("plain output")), (None, None));
    }

    #[test]
    fn progress_leaves_out_unset_fields() {
        assert_eq!(Progress::stage("pulling").percent(12.5).message("x").to_value(), json!({"stage": "pulling", "percent": 12.5, "message": "x"}));
    }
}
