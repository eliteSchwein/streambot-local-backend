use chrono::Utc;
use owo_colors::OwoColorize;

fn timestamp() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub(crate) fn log(level: &str, message: &str, color: &str) {
    let prefix = format!("[{}] [{}]", level, timestamp());

    match color {
        "red" => println!("{} {}", prefix.bright_black(), message.red()),
        "green" => println!("{} {}", prefix.bright_black(), message.green()),
        "yellow" => println!("{} {}", prefix.bright_black(), message.yellow()),
        "cyan" => println!("{} {}", prefix.bright_black(), message.cyan()),
        "magenta" => println!("{} {}", prefix.bright_black(), message.magenta()),
        "grey" => println!("{} {}", prefix.bright_black(), message.bright_black()),
        _ => println!("{} {}", prefix.bright_black(), message),
    }
}

pub fn error(message: &str) {
    log("error", message, "red");
}

pub fn success(message: &str) {
    log("info", message, "green");
}

pub fn regular(message: &str) {
    log("info", message, "white");
}

pub fn notice(message: &str) {
    log("info", message, "magenta");
}

pub fn info(message: &str) {
    log("info", message, "cyan");
}

pub fn warn(message: &str) {
    log("warn", message, "yellow");
}

/// `debug=true` in the `[logging]` section of `.env` (TS `isDebug()`); off until the `.env` is loaded.
pub fn is_debug() -> bool {
    crate::config::try_get()
        .and_then(|config| config.section("logging")?.get("debug"))
        .is_some_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "true" | "yes" | "1" | "on"))
}

pub fn debug(message: &str) {
    if !is_debug() { return; }
    log("debug", message, "grey");
}
