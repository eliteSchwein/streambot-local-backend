//! Running the tools of the update manager (git, apt, curl, npm, systemctl, the install scripts)
//! (TS UpdateHelper `run` and UpdateProgress `runStreaming`). One replaceable runner: the tests
//! never start a real tool.
use std::{future::Future, path::PathBuf, pin::Pin, sync::{Arc, LazyLock, RwLock}};

/// Called for every output line (`stderr` = true for the error stream).
pub type LineCallback = Arc<dyn Fn(&str, bool) + Send + Sync>;

#[derive(Clone, Default)]
pub struct Command {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// Extra environment variables on top of the inherited ones.
    pub env: Vec<(String, String)>,
    /// Streaming mode: output is reported line by line (`\r` counts as a line break, for progress meters).
    pub on_line: Option<LineCallback>,
}

pub type RunFuture = Pin<Box<dyn Future<Output = Result<String, String>> + Send>>;
pub type Runner = Arc<dyn Fn(Command) -> RunFuture + Send + Sync>;

fn process_runner() -> Runner { Arc::new(|command| Box::pin(run_process(command))) }

#[cfg(test)]
fn default_runner() -> Runner { Arc::new(|command| Box::pin(async move { Err(format!("{} is disabled in tests", command.program)) })) }
#[cfg(not(test))]
fn default_runner() -> Runner { process_runner() }

static RUNNER: LazyLock<RwLock<Runner>> = LazyLock::new(|| RwLock::new(default_runner()));

#[cfg(test)]
pub fn set_runner(runner: Option<Runner>) { *RUNNER.write().unwrap() = runner.unwrap_or_else(default_runner); }

async fn execute(command: Command) -> Result<String, String> {
    let runner = RUNNER.read().unwrap_or_else(|e| e.into_inner()).clone();
    runner(command).await
}

/// TS `run`: the trimmed stdout.
pub async fn run(program: &str, args: &[&str], cwd: Option<&std::path::Path>) -> Result<String, String> {
    execute(Command { program: program.into(), args: args.iter().map(|arg| (*arg).to_owned()).collect(), cwd: cwd.map(Into::into), ..Command::default() }).await
}

/// TS `runStreaming`.
pub async fn run_streaming(program: &str, args: &[&str], cwd: Option<&std::path::Path>, env: &[(&str, &str)], on_line: LineCallback) -> Result<String, String> {
    execute(Command { program: program.into(), args: args.iter().map(|arg| (*arg).to_owned()).collect(), cwd: cwd.map(Into::into),
        env: env.iter().map(|(key, value)| ((*key).to_owned(), (*value).to_owned())).collect(), on_line: Some(on_line) }).await
}

/// Splits text at `\r\n`, `\r` and `\n`; the last, unfinished part stays in `buffer`.
fn take_lines(buffer: &mut String, text: &str, mut each: impl FnMut(&str)) {
    buffer.push_str(text);
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut chars = buffer.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '\r' => { if chars.peek() == Some(&'\n') { chars.next(); } parts.push(std::mem::take(&mut current)); }
            '\n' => parts.push(std::mem::take(&mut current)),
            other => current.push(other),
        }
    }
    *buffer = current;
    for part in parts { let line = part.trim(); if !line.is_empty() { each(line); } }
}

async fn run_process(command: Command) -> Result<String, String> {
    use tokio::io::AsyncReadExt;
    let mut process = tokio::process::Command::new(&command.program);
    process.args(&command.args).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
    if let Some(cwd) = &command.cwd { process.current_dir(cwd); }
    for (key, value) in &command.env { process.env(key, value); }
    let mut child = process.spawn().map_err(|error| error.to_string())?;
    let (mut stdout, mut stderr) = (child.stdout.take().expect("piped"), child.stderr.take().expect("piped"));
    let on_line = command.on_line.clone();

    let out_callback = on_line.clone();
    let read_stdout = async move {
        let (mut collected, mut buffer, mut chunk) = (String::new(), String::new(), vec![0u8; 8192]);
        loop {
            let read = stdout.read(&mut chunk).await.unwrap_or(0);
            if read == 0 { break; }
            let text = String::from_utf8_lossy(&chunk[..read]).into_owned();
            // Same cap as the execFile buffer of the TS helper.
            if collected.len() < 8 * 1024 * 1024 { collected.push_str(&text); }
            if let Some(callback) = &out_callback { take_lines(&mut buffer, &text, |line| callback(line, false)); }
        }
        if let Some(callback) = &out_callback { let line = buffer.trim(); if !line.is_empty() { callback(line, false); } }
        collected
    };
    let read_stderr = async move {
        let (mut tail, mut buffer, mut chunk) = (String::new(), String::new(), vec![0u8; 8192]);
        loop {
            let read = stderr.read(&mut chunk).await.unwrap_or(0);
            if read == 0 { break; }
            let text = String::from_utf8_lossy(&chunk[..read]).into_owned();
            tail.push_str(&text);
            if tail.len() > 8192 { let cut = tail.len() - 8192; let cut = (cut..tail.len()).find(|index| tail.is_char_boundary(*index)).unwrap_or(0); tail = tail[cut..].to_owned(); }
            if let Some(callback) = &on_line { take_lines(&mut buffer, &text, |line| callback(line, true)); }
        }
        if let Some(callback) = &on_line { let line = buffer.trim(); if !line.is_empty() { callback(line, true); } }
        tail
    };
    let (collected, tail, status) = tokio::join!(read_stdout, read_stderr, child.wait());
    let status = status.map_err(|error| error.to_string())?;
    if status.success() { return Ok(collected.trim().to_owned()); }
    let reason = status.code().map_or_else(|| "signal".to_owned(), |code| format!("exit code {code}"));
    let details = tail.trim();
    Err(format!("Command failed ({reason}): {} {}{}", command.program, command.args.join(" "), if details.is_empty() { String::new() } else { format!("\n{details}") }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_meters_are_split_at_carriage_returns() {
        let mut buffer = String::new();
        let mut lines = Vec::new();
        take_lines(&mut buffer, "10%\r20%\r\nthird\nrest", |line| lines.push(line.to_owned()));
        assert_eq!((lines, buffer.as_str()), (vec!["10%".to_owned(), "20%".to_owned(), "third".to_owned()], "rest"));
        let mut more = Vec::new();
        take_lines(&mut buffer, " of it\n", |line| more.push(line.to_owned()));
        assert_eq!(more, vec!["rest of it"]);
    }

    /// The real process runner, on harmless shell commands only.
    #[tokio::test]
    async fn the_process_runner_reports_lines_and_failures() {
        let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = lines.clone();
        let callback: LineCallback = Arc::new(move |line, stderr| seen.lock().unwrap().push(format!("{}{line}", if stderr { "!" } else { "" })));
        let out = run_process(Command { program: "sh".into(), args: vec!["-c".into(), "echo one; printf 'a\\rb\\n'; echo bad >&2".into()], on_line: Some(callback), ..Command::default() }).await.unwrap();
        assert_eq!(out, "one\na\rb");
        let mut seen = lines.lock().unwrap().clone();
        seen.sort();
        assert_eq!(seen, vec!["!bad", "a", "b", "one"]);
        let error = run_process(Command { program: "sh".into(), args: vec!["-c".into(), "echo nope >&2; exit 3".into()], ..Command::default() }).await.unwrap_err();
        assert_eq!(error, "Command failed (exit code 3): sh -c echo nope >&2; exit 3\nnope");
        assert!(run_process(Command { program: "/nonexistent/tool".into(), ..Command::default() }).await.is_err());
    }
}
