//! The external tools of the webcam integration (v4l2-ctl, pactl, ffmpeg): one replaceable runner,
//! so the tests never start a real tool or touch a camera.
use std::{future::Future, pin::Pin, sync::{Arc, LazyLock, RwLock}, time::Duration};

pub type RunFuture = Pin<Box<dyn Future<Output = Result<String, String>> + Send>>;
/// `(program, args, extra environment)` -> stdout; the error carries stderr or the reason it did not start.
pub type Runner = Arc<dyn Fn(String, Vec<String>, Vec<(String, String)>) -> RunFuture + Send + Sync>;

fn process_runner() -> Runner {
    Arc::new(|program, args, env| Box::pin(async move {
        let output = tokio::process::Command::new(&program).args(&args).envs(env).stdin(std::process::Stdio::null()).kill_on_drop(true).output().await.map_err(|error| error.to_string())?;
        if output.status.success() { return Ok(String::from_utf8_lossy(&output.stdout).into_owned()); }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        Err(if stderr.is_empty() { format!("{program} exited with {}", output.status) } else { stderr })
    }))
}

#[cfg(test)]
fn default_runner() -> Runner { Arc::new(|program, _, _| Box::pin(async move { Err(format!("{program} is disabled in tests")) })) }
#[cfg(not(test))]
fn default_runner() -> Runner { process_runner() }

static RUNNER: LazyLock<RwLock<Runner>> = LazyLock::new(|| RwLock::new(default_runner()));

#[cfg(test)]
pub fn set_runner(runner: Option<Runner>) { *RUNNER.write().unwrap() = runner.unwrap_or_else(default_runner); }

pub async fn run(program: &str, args: &[&str]) -> Result<String, String> { run_with(program, args, &[], None).await }

/// With extra environment variables and an optional timeout (the child is killed when it elapses).
pub async fn run_with(program: &str, args: &[&str], env: &[(&str, &str)], timeout: Option<Duration>) -> Result<String, String> {
    let runner = RUNNER.read().unwrap_or_else(|e| e.into_inner()).clone();
    let call = runner(program.to_owned(), args.iter().map(|arg| (*arg).to_owned()).collect(), env.iter().map(|(key, value)| ((*key).to_owned(), (*value).to_owned())).collect());
    match timeout {
        Some(limit) => tokio::time::timeout(limit, call).await.unwrap_or_else(|_| Err(format!("{program} timed out"))),
        None => call.await,
    }
}

/// The runner is global: the tests that replace it run one after the other.
#[cfg(test)]
pub static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
