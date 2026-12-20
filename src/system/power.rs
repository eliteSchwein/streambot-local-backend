//! Reboot and shutdown of the machine (TS SystemHelper `rebootSystem`/`shutdownSystem`), the
//! `system/halt` and `system/restart` APIs and the `system` macro channel.
//! Not ported: the GPIO inputs of SystemHelper (`initGpio`), which need a GPIO library.
use crate::{abstracts::{api::{api_error, FnApi}, macro_task::{MacroTask, TaskFuture, Variables}}, internal::log, server::apis::register};
use serde_json::Value;
use std::{os::unix::fs::PermissionsExt, path::Path, process::Stdio, time::Duration};

#[derive(Clone, Copy)]
enum Action { Reboot, Shutdown }

fn executable(path: &str) -> bool {
    Path::new(path).metadata().is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// The commands to try, in order, for the tools that exist on this machine.
fn commands(action: Action, available: impl Fn(&str) -> bool) -> Vec<&'static str> {
    let candidates: [(&str, &str); 6] = match action {
        Action::Reboot => [("/usr/bin/systemctl", "/usr/bin/systemctl reboot -i"), ("/usr/bin/loginctl", "/usr/bin/loginctl reboot"), ("/sbin/shutdown", "/sbin/shutdown -r now"),
            ("/usr/sbin/shutdown", "/usr/sbin/shutdown -r now"), ("/sbin/reboot", "/sbin/reboot"), ("/bin/busybox", "/bin/busybox reboot")],
        Action::Shutdown => [("/usr/bin/systemctl", "/usr/bin/systemctl poweroff -i"), ("/usr/bin/loginctl", "/usr/bin/loginctl poweroff"), ("/sbin/shutdown", "/sbin/shutdown -h now"),
            ("/usr/sbin/shutdown", "/usr/sbin/shutdown -h now"), ("/sbin/poweroff", "/sbin/poweroff"), ("/bin/busybox", "/bin/busybox poweroff")],
    };
    let mut list: Vec<&'static str> = candidates.into_iter().filter(|(tool, _)| available(tool)).map(|(_, command)| command).collect();
    list.push(match action { Action::Reboot => "reboot", Action::Shutdown => "poweroff" });
    list
}

async fn execute(command: &str) -> Result<(), String> {
    let output = tokio::process::Command::new("sh").arg("-c").arg(command).stdin(Stdio::null()).output().await.map_err(|error| error.to_string())?;
    if !output.stdout.is_empty() { println!("{}", String::from_utf8_lossy(&output.stdout)); }
    if !output.stderr.is_empty() { eprintln!("{}", String::from_utf8_lossy(&output.stderr)); }
    if output.status.success() { Ok(()) } else { Err(format!("Command failed: {command}\n{}", String::from_utf8_lossy(&output.stderr))) }
}

async fn run(action: Action) {
    let (done, name) = match action { Action::Reboot => ("Reboot command issued.", "Reboot"), Action::Shutdown => ("Shutdown command issued.", "Shutdown") };
    let mut last_error = None;
    for command in commands(action, executable) {
        match execute(command).await {
            Ok(()) => { log::regular(done); return; }
            Err(error) => last_error = Some(error),
        }
    }
    if let Some(error) = last_error { log::warn(&error); }
    log::warn(&format!("{name} failed: no valid command found."));
}

pub async fn reboot() { run(Action::Reboot).await }
pub async fn shutdown() { run(Action::Shutdown).await }

pub struct SystemMacroTask;
impl MacroTask for SystemMacroTask {
    fn channel(&self) -> &'static str { "system" }
    fn handle<'a>(&'a self, method: &'a str, _data: Value, _variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            match method {
                "reboot" | "restart" => { log::regular("system macro: triggering reboot"); reboot().await; }
                "shutdown" | "halt" | "poweroff" => { log::regular("system macro: triggering shutdown"); shutdown().await; }
                other => log::warn(&format!("invalid system method: {other}")),
            }
            Ok(())
        })
    }
}

pub fn register_task() { crate::macros::register_task(SystemMacroTask); }

pub fn register_apis() -> Result<(), String> {
    // The process is restarted by its supervisor (service manager) after it exits.
    register(FnApi::get("system/restart", "restart", |_| async move {
        crate::internal::runtime::spawn(async { tokio::time::sleep(Duration::from_millis(250)).await; std::process::exit(1) });
        Value::Null
    }))?;
    register(FnApi::post("system/halt", "halt_system", |data| async move {
        if !data.get("target").is_some_and(|target| crate::macros::js::truthy(target)) { return api_error("missing target"); }
        match data["target"].as_str() {
            Some("reboot") => reboot().await,
            Some("halt") => shutdown().await,
            _ => return api_error("invalid target"),
        }
        Value::Null
    }))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_follow_the_installed_tools() {
        assert_eq!(commands(Action::Reboot, |_| false), ["reboot"]);
        assert_eq!(commands(Action::Shutdown, |tool| tool == "/usr/bin/systemctl" || tool == "/sbin/shutdown"),
            ["/usr/bin/systemctl poweroff -i", "/sbin/shutdown -h now", "poweroff"]);
        assert_eq!(commands(Action::Reboot, |tool| tool == "/bin/busybox"), ["/bin/busybox reboot", "reboot"]);
    }
}
