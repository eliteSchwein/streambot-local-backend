//! The commands of the managed Ollama (systemctl, loginctl): one replaceable runner, so the tests never
//! reach the real user manager.
use std::{future::Future, pin::Pin, sync::{Arc, LazyLock, RwLock}, time::Duration};

pub type RunFuture = Pin<Box<dyn Future<Output = Result<String, String>> + Send>>;
/// `(program, args)` -> trimmed stdout; the error carries stderr or the reason it did not start.
pub type Runner = Arc<dyn Fn(String, Vec<String>) -> RunFuture + Send + Sync>;

fn process_runner() -> Runner {
    Arc::new(|program, args| Box::pin(async move {
        let output = tokio::process::Command::new(&program).args(&args).stdin(std::process::Stdio::null()).kill_on_drop(true).output().await.map_err(|error| error.to_string())?;
        if output.status.success() { return Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned()); }
        let details = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let details = if details.is_empty() { String::from_utf8_lossy(&output.stdout).trim().to_owned() } else { details };
        Err(if details.is_empty() { format!("exited with {}", output.status) } else { details })
    }))
}

#[cfg(test)]
fn default_runner() -> Runner { Arc::new(|program, _| Box::pin(async move { Err(format!("{program} is disabled in tests")) })) }
#[cfg(not(test))]
fn default_runner() -> Runner { process_runner() }

static RUNNER: LazyLock<RwLock<Runner>> = LazyLock::new(|| RwLock::new(default_runner()));

#[cfg(test)]
pub fn set_runner(runner: Option<Runner>) { *RUNNER.write().unwrap() = runner.unwrap_or_else(default_runner); }

/// TS `runCommand`: 60 s, and a failure reads `<command> <args> failed: <details>`.
pub async fn run(command: &str, args: &[&str]) -> Result<String, String> {
    let runner = RUNNER.read().unwrap_or_else(|e| e.into_inner()).clone();
    let call = runner(command.to_owned(), args.iter().map(|arg| (*arg).to_owned()).collect());
    let result = tokio::time::timeout(Duration::from_secs(60), call).await.unwrap_or_else(|_| Err("timed out".into()));
    result.map_err(|details| format!("{command} {} failed: {details}", args.join(" ")))
}

pub async fn systemctl_user(args: &[&str]) -> Result<String, String> {
    let mut all = vec!["--user"];
    all.extend_from_slice(args);
    run("systemctl", &all).await
}

/// The runner is global: the tests that replace it run one after the other.
#[cfg(test)]
pub static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
