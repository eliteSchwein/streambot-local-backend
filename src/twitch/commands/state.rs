//! Runtime state of chat commands (TS helper/CommandHelper.ts): whether error replies are shown and
//! which commands are temporarily enabled/disabled.
use anyhow::{bail, Result};
use serde_json::Value;
use std::{collections::HashMap, sync::{atomic::{AtomicBool, Ordering}, Mutex, OnceLock}};

static SHOW_ERROR_MESSAGE: AtomicBool = AtomicBool::new(true);

pub fn show_error_message() -> bool { SHOW_ERROR_MESSAGE.load(Ordering::Relaxed) }
pub fn set_show_error_message(show: bool) { SHOW_ERROR_MESSAGE.store(show, Ordering::Relaxed); }

static ENABLED: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();

fn enabled_map() -> std::sync::MutexGuard<'static, HashMap<String, bool>> {
    ENABLED.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// TS `normalizeCommandName`: trimmed, without leading `!`, lowercase.
pub fn normalize_name(name: &str) -> String { name.trim().trim_start_matches('!').to_lowercase() }

/// TS `resetCommandRuntimeStates`: every configured command starts as its file says (`enabled: false` disables).
pub fn reset(commands: &[(String, Value)]) { reset_in(&mut enabled_map(), commands); }

fn reset_in(enabled: &mut HashMap<String, bool>, commands: &[(String, Value)]) {
    enabled.clear();
    for (name, config) in commands {
        enabled.insert(normalize_name(name), config.get("enabled") != Some(&Value::Bool(false)));
    }
}

pub fn runtime_enabled(name: &str, default_enabled: bool) -> bool {
    enabled_map().get(&normalize_name(name)).copied().unwrap_or(default_enabled)
}

pub fn set_runtime_enabled(name: &str, enabled: bool) -> Result<bool> {
    let name = normalize_name(name);
    if name.is_empty() { bail!("command name is required"); }
    enabled_map().insert(name, enabled);
    Ok(enabled)
}

pub fn toggle_runtime_enabled(name: &str, default_enabled: bool) -> Result<bool> {
    set_runtime_enabled(name, !runtime_enabled(name, default_enabled))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn names_normalize_and_states_reset() {
        assert_eq!(normalize_name("  !!Hug "), "hug");
        let mut map = HashMap::new();
        reset_in(&mut map, &[("State_A".into(), json!({"enabled": false})), ("State_B".into(), json!({}))]);
        assert_eq!(map, HashMap::from([("state_a".to_owned(), false), ("state_b".to_owned(), true)]));
    }

    #[test]
    fn runtime_state_toggles() {
        // Unique names: the map is shared with the other tests.
        assert!(runtime_enabled("state_unknown", true) && !runtime_enabled("state_unknown", false), "unknown commands use the default");
        set_runtime_enabled("!State_Toggle", false).unwrap();
        assert!(!runtime_enabled("state_toggle", true));
        assert_eq!(toggle_runtime_enabled("state_toggle", true).unwrap(), true);
        assert!(set_runtime_enabled("  ", true).is_err());
    }

    #[test]
    fn error_messages_toggle() {
        set_show_error_message(false);
        assert!(!show_error_message());
        set_show_error_message(true);
        assert!(show_error_message());
    }
}
