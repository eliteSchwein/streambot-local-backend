//! The external tools of the music player (mpv, ffmpeg, yt-dlp, streamrip): one replaceable runner,
//! so the tests never start one.
use std::{future::Future, pin::Pin, sync::{Arc, LazyLock, RwLock}};

pub type RunFuture = Pin<Box<dyn Future<Output = Result<String, String>> + Send>>;
/// `(program, args)` -> stdout; the error carries stderr (or the reason the tool did not start).
pub type Runner = Arc<dyn Fn(String, Vec<String>) -> RunFuture + Send + Sync>;

fn process_runner() -> Runner {
    Arc::new(|program, args| Box::pin(async move {
        let output = tokio::process::Command::new(&program).args(&args).stdin(std::process::Stdio::null()).output().await.map_err(|error| error.to_string())?;
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if output.status.success() { Ok(String::from_utf8_lossy(&output.stdout).into_owned()) }
        else { Err(if stderr.is_empty() { format!("{program} exited with {}", output.status) } else { stderr }) }
    }))
}

#[cfg(test)]
fn default_runner() -> Runner { Arc::new(|program, _| Box::pin(async move { Err(format!("{program} is disabled in tests")) })) }
#[cfg(not(test))]
fn default_runner() -> Runner { process_runner() }

static RUNNER: LazyLock<RwLock<Runner>> = LazyLock::new(|| RwLock::new(default_runner()));

#[cfg(test)]
pub fn set_runner(runner: Option<Runner>) { *RUNNER.write().unwrap() = runner.unwrap_or_else(default_runner); }

pub async fn run(program: &str, args: &[&str]) -> Result<String, String> {
    let runner = RUNNER.read().unwrap_or_else(|e| e.into_inner()).clone();
    runner(program.to_owned(), args.iter().map(|arg| (*arg).to_owned()).collect()).await
}

/// TS `isCommandAvailable`: the tool answers `--version`.
pub async fn available(program: &str) -> bool { run(program, &["--version"]).await.is_ok() }
