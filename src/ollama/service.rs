//! The managed Ollama as a systemd user service (TS OllamaHelper): the unit, the `ollama` CLI link, lingering,
//! and the directories. Everything is relative to a `Layout`, so the tests work in a temporary home.
use super::{client::LOCAL_HOST, tools};
use crate::internal::log;
use std::{os::unix::fs::symlink, path::{Path, PathBuf}};

pub const SERVICE_NAME: &str = "streambot-ollama.service";

#[derive(Clone)]
pub struct Layout { home: PathBuf }

impl Layout {
    /// This machine's home. Under test it is a temporary directory instead: the code that removes the install,
    /// the service and the models must never reach the real one.
    pub fn real() -> Self {
        #[cfg(test)]
        { static HOME: std::sync::LazyLock<PathBuf> = std::sync::LazyLock::new(|| std::env::temp_dir().join(format!("streambot-ollama-test-home-{}", std::process::id()))); return Self { home: HOME.clone() }; }
        #[cfg(not(test))]
        Self { home: PathBuf::from(std::env::var_os("HOME").unwrap_or_default()) }
    }
    #[cfg(test)]
    pub fn at(home: &Path) -> Self { Self { home: home.to_owned() } }
    pub fn root(&self) -> PathBuf { self.home.join(".local/share/streambot/ollama") }
    pub fn binary(&self) -> PathBuf { self.root().join("bin/ollama") }
    pub fn models(&self) -> PathBuf { self.root().join("models") }
    pub fn service_path(&self) -> PathBuf { self.home.join(".config/systemd/user").join(SERVICE_NAME) }
    pub fn cli_link(&self) -> PathBuf { self.home.join(".local/bin/ollama") }
    pub fn is_installed(&self) -> bool { self.binary().exists() }
    pub fn is_service_installed(&self) -> bool { self.service_path().exists() }
}

fn user_name() -> String { std::env::var("USER").or_else(|_| std::env::var("LOGNAME")).unwrap_or_default() }

/// TS `getOllamaServiceEnvironment`; creates the directories. `TMPDIR` is inside the root because /tmp is too small
/// on the Raspberry Pi for newer Ollama versions. `OLLAMA_VULKAN` / `OLLAMA_IGPU_ENABLE` keep a value from our own environment.
pub fn environment(layout: &Layout, vulkan: Option<String>, igpu: Option<String>) -> std::io::Result<Vec<(String, String)>> {
    let root = layout.root();
    let [home, models, cache, config, tmp] = ["home", "models", "cache", "config", "tmp"].map(|name| root.join(name));
    for directory in [&root, &home, &models, &cache, &config, &tmp] { std::fs::create_dir_all(directory)?; }
    let path = |path: &Path| path.to_string_lossy().into_owned();
    Ok(vec![
        ("HOME".into(), path(&home)),
        ("XDG_CACHE_HOME".into(), path(&cache)),
        ("XDG_CONFIG_HOME".into(), path(&config)),
        ("TMPDIR".into(), path(&tmp)),
        ("OLLAMA_MODELS".into(), path(&models)),
        ("OLLAMA_HOST".into(), LOCAL_HOST.into()),
        // The Vulkan backend (bundled in lib/ollama/vulkan) covers GPUs without CUDA/ROCm: Intel/AMD iGPUs, Raspberry Pi 5 (Mesa v3dv).
        ("OLLAMA_VULKAN".into(), vulkan.unwrap_or_else(|| "1".into())),
        // Ollama drops integrated GPUs by default; allow them.
        ("OLLAMA_IGPU_ENABLE".into(), igpu.unwrap_or_else(|| "1".into())),
        ("LD_LIBRARY_PATH".into(), format!("{}:{}", path(&root.join("lib/ollama")), path(&root.join("lib")))),
    ])
}

fn escape(value: &str) -> String { value.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%") }

pub fn unit(layout: &Layout, environment: &[(String, String)]) -> String {
    let environment: Vec<String> = environment.iter().map(|(key, value)| format!("Environment=\"{key}={}\"", escape(value))).collect();
    ["[Unit]", "Description=Ollama for Streambot", "After=network-online.target", "", "[Service]", "Type=simple",
        &format!("ExecStart=\"{}\" serve", escape(&layout.binary().to_string_lossy())), &environment.join("\n"), "Restart=on-failure", "RestartSec=3", "", "[Install]", "WantedBy=default.target", ""].join("\n")
}

fn real_environment(layout: &Layout) -> std::io::Result<Vec<(String, String)>> { environment(layout, std::env::var("OLLAMA_VULKAN").ok(), std::env::var("OLLAMA_IGPU_ENABLE").ok()) }

/// Links `~/.local/bin/ollama` to the managed binary, unless something else is there.
pub fn link_cli(layout: &Layout) {
    let (link, binary) = (layout.cli_link(), layout.binary());
    let result = (|| -> std::io::Result<()> {
        if let Ok(meta) = std::fs::symlink_metadata(&link) {
            if !meta.file_type().is_symlink() { log::notice(&format!("{} exists and is not managed by streambot, skip ollama cli link", link.display())); return Ok(()); }
            if std::fs::read_link(&link)? == binary { return Ok(()); }
            std::fs::remove_file(&link)?;
        }
        if let Some(parent) = link.parent() { std::fs::create_dir_all(parent)?; }
        symlink(&binary, &link)?;
        log::success(&format!("ollama cli linked to {}", link.display()));
        Ok(())
    })();
    if let Err(error) = result { log::warn(&format!("failed to link ollama cli: {error}")); }
}

pub fn unlink_cli(layout: &Layout) {
    let link = layout.cli_link();
    let result = (|| -> std::io::Result<()> {
        if let Ok(meta) = std::fs::symlink_metadata(&link) {
            if meta.file_type().is_symlink() && std::fs::read_link(&link)? == layout.binary() { std::fs::remove_file(&link)?; }
        }
        Ok(())
    })();
    if let Err(error) = result { log::warn(&format!("failed to remove ollama cli link: {error}")); }
}

/// Without lingering, user services stop when the last session ends and only start once the user logs in.
async fn ensure_linger() {
    let user = user_name();
    let result = async {
        if tools::run("loginctl", &["show-user", &user, "--property=Linger", "--value"]).await? == "yes" { return Ok(()); }
        tools::run("loginctl", &["enable-linger", &user]).await?;
        log::success("enabled systemd lingering for the ollama user service");
        Ok::<(), String>(())
    }.await;
    if let Err(error) = result { log::warn(&format!("could not enable lingering, ollama only runs while the user is logged in (run \"sudo loginctl enable-linger {user}\"): {error}")); }
}

pub async fn install_service(layout: &Layout) -> Result<(), String> {
    let path = layout.service_path();
    let wanted = unit(layout, &real_environment(layout).map_err(|error| error.to_string())?);
    let changed = std::fs::read_to_string(&path).ok().as_deref() != Some(wanted.as_str());
    if changed {
        if let Some(parent) = path.parent() { std::fs::create_dir_all(parent).map_err(|error| error.to_string())?; }
        std::fs::write(&path, &wanted).map_err(|error| error.to_string())?;
        tools::systemctl_user(&["daemon-reload"]).await?;
        log::success(&format!("ollama service written to {}", path.display()));
    }
    link_cli(layout);
    ensure_linger().await;
    tools::systemctl_user(&["enable", SERVICE_NAME]).await?;
    // Pick up a changed unit (e.g. a new environment) on a running service.
    tools::systemctl_user(&[if changed { "restart" } else { "start" }, SERVICE_NAME]).await.map(|_| ())
}

/// Returns whether a service was removed.
pub async fn uninstall_service(layout: &Layout) -> bool {
    unlink_cli(layout);
    if !layout.is_service_installed() { return false; }
    if let Err(error) = tools::systemctl_user(&["disable", "--now", SERVICE_NAME]).await { log::warn(&format!("failed to stop ollama service: {error}")); }
    let _ = std::fs::remove_file(layout.service_path());
    if let Err(error) = tools::systemctl_user(&["daemon-reload"]).await { log::warn(&format!("systemd daemon-reload failed: {error}")); }
    log::success("ollama service uninstalled");
    true
}

/// Deletes the downloaded models but keeps the (empty) directory for a later switch back.
pub fn delete_models(layout: &Layout) -> Result<(), String> {
    let models = layout.models();
    if !models.exists() { return Ok(()); }
    std::fs::remove_dir_all(&models).and_then(|_| std::fs::create_dir_all(&models)).map_err(|error| error.to_string())?;
    log::success(&format!("deleted local ollama models from {}", models.display()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn temp_home() -> PathBuf { let home = std::env::temp_dir().join(format!("streambot-ollama-home-{}", uuid::Uuid::new_v4())); std::fs::create_dir_all(&home).unwrap(); home }

    #[test]
    fn the_unit_carries_the_environment_with_the_state_inside_the_root() {
        let home = temp_home();
        let layout = Layout::at(&home);
        let environment = environment(&layout, None, Some("0".into())).unwrap();
        let root = layout.root();
        let value = |key: &str| environment.iter().find(|(name, _)| name == key).unwrap().1.clone();
        assert_eq!((value("TMPDIR"), value("OLLAMA_MODELS"), value("OLLAMA_HOST"), value("OLLAMA_VULKAN"), value("OLLAMA_IGPU_ENABLE")), (root.join("tmp").to_string_lossy().into_owned(), root.join("models").to_string_lossy().into_owned(), "127.0.0.1:11434".to_owned(), "1".to_owned(), "0".to_owned()));
        assert!(root.join("tmp").is_dir() && root.join("cache").is_dir());
        let text = unit(&layout, &[("A".into(), "x\"y%z\\".into())]);
        assert!(text.contains("Environment=\"A=x\\\"y%%z\\\\\"") && text.contains(&format!("ExecStart=\"{}\" serve", layout.binary().display())) && text.ends_with("WantedBy=default.target\n"), "{text}");
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn the_cli_link_is_only_made_and_removed_when_it_is_ours() {
        let home = temp_home();
        let layout = Layout::at(&home);
        link_cli(&layout);
        assert_eq!(std::fs::read_link(layout.cli_link()).unwrap(), layout.binary());
        link_cli(&layout);
        unlink_cli(&layout);
        assert!(std::fs::symlink_metadata(layout.cli_link()).is_err());
        // Something else at that path stays untouched.
        std::fs::write(layout.cli_link(), "mine").unwrap();
        link_cli(&layout);
        unlink_cli(&layout);
        assert_eq!(std::fs::read_to_string(layout.cli_link()).unwrap(), "mine");
        let _ = std::fs::remove_dir_all(home);
    }

    #[tokio::test]
    async fn the_service_is_written_once_and_a_changed_unit_restarts_it() {
        let _serial = tools::SERIAL.lock().await;
        let home = temp_home();
        let layout = Layout::at(&home);
        let calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        tools::set_runner(Some(Arc::new(move |program, args| { let seen = seen.clone(); Box::pin(async move {
            seen.lock().unwrap().push(format!("{program} {}", args.join(" ")));
            Ok(if program == "loginctl" && args[0] == "show-user" { "yes".to_owned() } else { String::new() })
        }) })));
        install_service(&layout).await.unwrap();
        install_service(&layout).await.unwrap();
        let recorded = calls.lock().unwrap().clone();
        let user = user_name();
        assert_eq!(recorded, ["systemctl --user daemon-reload".to_owned(), format!("loginctl show-user {user} --property=Linger --value"), format!("systemctl --user enable {SERVICE_NAME}"), format!("systemctl --user restart {SERVICE_NAME}"),
            format!("loginctl show-user {user} --property=Linger --value"), format!("systemctl --user enable {SERVICE_NAME}"), format!("systemctl --user start {SERVICE_NAME}")]);
        assert!(layout.is_service_installed());
        assert!(uninstall_service(&layout).await);
        assert!(!layout.is_service_installed() && !uninstall_service(&layout).await);
        tools::set_runner(None);
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn deleting_the_models_keeps_the_directory() {
        let home = temp_home();
        let layout = Layout::at(&home);
        std::fs::create_dir_all(layout.models().join("blobs")).unwrap();
        delete_models(&layout).unwrap();
        assert!(layout.models().is_dir() && std::fs::read_dir(layout.models()).unwrap().next().is_none());
        let _ = std::fs::remove_dir_all(home);
    }
}
