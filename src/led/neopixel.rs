//! NeoPixel strips (TS NeopixelHelper, `api/Neopixel/*`, NeopixelMacroTask). A root daemon owns
//! the GPIO and listens on a Unix socket; each update is one JSON line
//! `{"command":"set","gpio","color","count","index"?}` answered by `{"ok":true}` or `{"ok":false,"error"}`.
//! Failures are only logged at debug level: a machine without the daemon is a normal setup.
//! The strips are `neopixel.<name>: {gpio, amount, heartbeat_index?}` in `integrations.json`; the
//! default `tablet_leds` strip is written back when missing, so removing it does not stick.
use crate::{abstracts::{api::{api_error, FnApi}, macro_task::{MacroTask, TaskFuture, Variables}}, integrations, internal::{log, runtime}, macros::{self, js}, server::apis::register};
use serde_json::{json, Value};
use std::{path::PathBuf, sync::{Mutex, MutexGuard}, time::Duration};
use tokio::{io::{AsyncBufReadExt, AsyncWriteExt, BufReader}, net::UnixStream};

#[cfg(not(test))]
fn socket_path() -> PathBuf { PathBuf::from("/run/stream-overlord-neopixel/neopixel.sock") }

/// The tests never talk to a real daemon: they get a path in a temp folder that nothing listens on.
#[cfg(test)]
pub static TEST_SOCKET: Mutex<Option<PathBuf>> = Mutex::new(None);

#[cfg(test)]
fn socket_path() -> PathBuf {
    let mut socket = TEST_SOCKET.lock().unwrap_or_else(|e| e.into_inner());
    socket.get_or_insert_with(|| std::env::temp_dir().join(format!("streambot-neopixel-test-{}/neopixel.sock", uuid::Uuid::new_v4()))).clone()
}

const NAMED_COLORS: [(&str, &str); 10] = [("black", "#000000"), ("red", "#ff0000"), ("green", "#00ff00"), ("blue", "#0000ff"), ("white", "#ffffff"),
    ("yellow", "#ffff00"), ("cyan", "#00ffff"), ("magenta", "#ff00ff"), ("orange", "#ffa500"), ("purple", "#800080")];

/// TS `parseColor`: a name or hex (`#RRGGBB`, `RRGGBB`, `#RGB`). Only used to check the colour; the daemon gets the original text.
fn parse_color(input: &str) -> Result<(u8, u8, u8), String> {
    let lower = input.trim().to_lowercase();
    let named = NAMED_COLORS.iter().find(|(name, _)| *name == lower).map_or(lower.as_str(), |(_, hex)| hex);
    let hex = named.strip_prefix('#').unwrap_or(named);
    let valid = hex.chars().all(|ch| ch.is_ascii_hexdigit());
    let byte = |text: &str| u8::from_str_radix(text, 16).unwrap_or(0);
    match (valid, hex.len()) {
        (true, 6) => Ok((byte(&hex[0..2]), byte(&hex[2..4]), byte(&hex[4..6]))),
        (true, 3) => Ok((byte(&hex[0..1].repeat(2)), byte(&hex[1..2].repeat(2)), byte(&hex[2..3].repeat(2)))),
        _ => Err(format!("Invalid color \"{input}\". Use names (black/red/green/blue/...) or hex (#RRGGBB / RRGGBB / #RGB).")),
    }
}

// ---- the daemon -----------------------------------------------------------------------------

/// One request: `Ok` when the daemon answered `ok`, else why not.
async fn send_command(command: &Value) -> Result<(), String> {
    let exchange = async {
        let mut stream = UnixStream::connect(socket_path()).await.map_err(|error| error.to_string())?;
        stream.write_all(format!("{command}\n").as_bytes()).await.map_err(|error| error.to_string())?;
        let mut line = String::new();
        let read = BufReader::new(&mut stream).read_line(&mut line).await.map_err(|error| error.to_string())?;
        if read == 0 { return Err("neopixel daemon closed the connection without a response".to_owned()); }
        let line = line.trim();
        match serde_json::from_str::<Value>(line) {
            Ok(response) if js::truthy(&response["ok"]) => Ok(()),
            Ok(response) => Err(response.get("error").filter(|error| js::truthy(error)).map_or_else(|| "unknown daemon error".to_owned(), js::to_string)),
            Err(_) => Err(format!("invalid daemon response: {line}")),
        }
    };
    tokio::time::timeout(Duration::from_secs(2), exchange).await.unwrap_or_else(|_| Err("neopixel daemon timed out".to_owned()))
}

/// TS `callPythonSet`: from `index` to the end of the strip (all of it without an index).
async fn call_set(gpio: &Value, count: Option<&Value>, color: &str, index: Option<&Value>) {
    let mut command = json!({"command": "set", "gpio": gpio, "color": color});
    if let Some(count) = count.filter(|count| count.is_number()) { command["count"] = count.clone(); }
    if let Some(index) = index { command["index"] = index.clone(); }
    if let Err(error) = send_command(&command).await { log::debug(&format!("neopixel call failed: {error}")); }
}

// ---- strips ---------------------------------------------------------------------------------

struct Strip { name: String, gpio: Value, amount: Value }

#[derive(Default)]
struct State { strips: Vec<Strip>, heartbeat: Vec<(String, Value)>, configured: bool }

static STATE: Mutex<State> = Mutex::new(State { strips: Vec::new(), heartbeat: Vec::new(), configured: false });

fn state() -> MutexGuard<'static, State> { STATE.lock().unwrap_or_else(|e| e.into_inner()) }

fn is_integer(value: &Value) -> bool { value.as_f64().is_some_and(|number| number.is_finite() && number.fract() == 0.0) }

/// TS `initNeopixels`: reads the strips and sets all of them to black.
pub async fn init() {
    log::regular("init neopixels");
    let section = integrations::ensure_default_neopixel().await;
    let strips = {
        let mut state = state();
        state.strips.clear();
        state.heartbeat.clear();
        state.configured = false;
        if section.is_empty() { log::warn("No neopixel config entries found."); return; }
        for (name, config) in &section {
            let (gpio, amount) = (&config["gpio"], &config["amount"]);
            if !gpio.is_number() || !amount.is_number() { continue; }
            state.strips.push(Strip { name: name.clone(), gpio: gpio.clone(), amount: amount.clone() });
            let beat = &config["heartbeat_index"];
            if beat.is_number() && is_integer(beat) && beat.as_f64() >= Some(0.0) && beat.as_f64() < amount.as_f64() { state.heartbeat.push((name.clone(), beat.clone())); }
        }
        state.configured = !state.strips.is_empty();
        if !state.configured { log::warn("Neopixel config parsed but no valid strips were created."); return; }
        state.strips.iter().map(|strip| (strip.gpio.clone(), strip.amount.clone())).collect::<Vec<_>>()
    };
    for (gpio, amount) in strips { call_set(&gpio, Some(&amount), "black", None).await; }
}

/// TS `colorNeopixel`: `index` colours from there to the end of the strip.
pub async fn color(name: &str, color: &Value, index: Option<&Value>) {
    let index = index.filter(|index| !index.is_null());
    let strip = {
        let state = state();
        if !state.configured { return log::warn("Neopixels not initialized. Call initNeopixels() first."); }
        match state.strips.iter().find(|strip| strip.name == name) {
            Some(strip) => (strip.gpio.clone(), strip.amount.clone()),
            None => return log::warn(&format!("Unknown neopixel strip \"{name}\".")),
        }
    };
    let Some(text) = color.as_str() else { return log::warn("Parsing LED color failed: input.trim is not a function") };
    if let Err(message) = parse_color(text) { return log::warn(&format!("Parsing LED color failed: {message}")); }
    if let Some(index) = index {
        let amount = strip.1.as_f64().unwrap_or(0.0);
        if !is_integer(index) || index.as_f64() < Some(0.0) || index.as_f64() >= Some(amount) {
            return log::warn(&format!("index out of range: {} (0..{})", js::to_string(index), js::to_string(&js::number(amount - 1.0))));
        }
    }
    call_set(&strip.0, Some(&strip.1), text, index).await;
}

/// TS `pulseHeartbeatLeds`: the heartbeat LEDs go green for 25 ms.
pub async fn pulse_heartbeat() {
    let beats: Vec<(Value, Value, Value)> = {
        let state = state();
        if !state.configured { return; }
        state.heartbeat.iter().filter_map(|(name, index)| {
            let strip = state.strips.iter().find(|strip| strip.name == *name)?;
            (index.as_f64() >= Some(0.0) && index.as_f64() < strip.amount.as_f64()).then(|| (strip.gpio.clone(), strip.amount.clone(), index.clone()))
        }).collect()
    };
    for (gpio, amount, index) in &beats { call_set(gpio, Some(amount), "green", Some(index)).await; }
    tokio::time::sleep(Duration::from_millis(25)).await;
    for (gpio, amount, index) in &beats { call_set(gpio, Some(amount), "black", Some(index)).await; }
}

/// The 15 second scheduler of TS `initialSchedulers`.
pub fn start_heartbeat() {
    runtime::spawn(async {
        let period = Duration::from_secs(15);
        let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop { ticker.tick().await; runtime::spawn(pulse_heartbeat()); }
    });
}

// ---- macro channel and APIs -----------------------------------------------------------------

struct NeopixelMacroTask;
impl MacroTask for NeopixelMacroTask {
    fn channel(&self) -> &'static str { "neopixel" }
    fn handle<'a>(&'a self, method: &'a str, data: Value, _variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            if method != "color" { log::warn("invalid neopixel method"); return Ok(()); }
            let Some(name) = data.get("name").filter(|name| js::truthy(name)) else { log::warn("neopixel name missing"); return Ok(()) };
            let Some(color_value) = data.get("color").filter(|color| js::truthy(color)) else { log::warn("neopixel color missing"); return Ok(()) };
            color(&js::to_string(name), color_value, data.get("index")).await;
            Ok(())
        })
    }
}

pub fn register_task() { macros::register_task(NeopixelMacroTask); }

fn text(data: &Value, key: &str) -> String { data.get(key).filter(|value| !value.is_null()).map(js::to_string).unwrap_or_default().trim().to_owned() }

/// `Number(data[key])` (`NaN` when missing).
fn number(data: &Value, key: &str) -> f64 { data.get(key).map_or(f64::NAN, js::to_number) }

/// `parseInt` of a value that may be a number or text.
fn parse_int(value: &Value) -> Value {
    let text = js::to_string(value);
    let digits: String = text.trim().chars().enumerate().take_while(|(position, ch)| ch.is_ascii_digit() || (*position == 0 && matches!(ch, '-' | '+'))).map(|(_, ch)| ch).collect();
    digits.parse::<i64>().map_or(Value::Null, |number| json!(number))
}

pub fn register_apis() -> Result<(), String> {
    register(FnApi::post("neopixel/color", "color_neopixel", |data| async move {
        if !data.get("name").is_some_and(js::truthy) { return api_error("missing name"); }
        if !data.get("color").is_some_and(js::truthy) { return api_error("missing color"); }
        // `if (data.index) data.index = parseInt(data.index)`; NaN is not a valid index either.
        let index = data.get("index").filter(|index| js::truthy(index)).map(|index| match parse_int(index) { Value::Null => json!("NaN"), parsed => parsed });
        color(&js::to_string(&data["name"]), &data["color"], index.as_ref().or_else(|| data.get("index"))).await;
        Value::Null
    }))?;
    register(FnApi::post("neopixel/add", "neopixel_add", |data| async move {
        let heartbeat = data.get("heartbeat_index").filter(|value| !value.is_null() && !js::to_string(value).trim().is_empty()).map(js::to_number);
        match integrations::add_neopixel(&text(&data, "name"), number(&data, "gpio"), number(&data, "amount"), heartbeat).await {
            Ok(()) => { init().await; json!({"status": "okay"}) }
            Err(error) => api_error(error),
        }
    }))?;
    register(FnApi::post("neopixel/remove", "neopixel_remove", |data| async move {
        match integrations::remove_neopixel(&text(&data, "name")).await {
            Ok(()) => { init().await; json!({"status": "okay"}) }
            Err(error) => api_error(error),
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::integrations::{TEST_PATH, TEST_SERIAL};
    use std::sync::Arc;
    use tokio::{io::AsyncReadExt, net::UnixListener};

    /// A daemon that records the command lines and answers `reply`.
    struct Daemon { seen: Arc<Mutex<Vec<String>>> }
    impl Daemon {
        fn start(reply: &'static str) -> Self {
            let path = socket_path();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let listener = UnixListener::bind(&path).unwrap();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let recorded = seen.clone();
            tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else { return };
                    let mut data = Vec::new();
                    let mut byte = [0u8; 1];
                    while stream.read(&mut byte).await.is_ok_and(|read| read == 1) { if byte[0] == b'\n' { break; } data.push(byte[0]); }
                    recorded.lock().unwrap().push(String::from_utf8_lossy(&data).into_owned());
                    let _ = stream.write_all(format!("{reply}\n").as_bytes()).await;
                }
            });
            Self { seen }
        }
        fn lines(&self) -> Vec<String> { std::mem::take(&mut *self.seen.lock().unwrap()) }
    }

    /// A temp document, and a fresh socket path nothing listens on.
    struct Sandbox(PathBuf);
    impl Sandbox {
        fn new(document: Value) -> Self {
            let path = std::env::temp_dir().join(format!("streambot-neopixel-doc-{}.json", uuid::Uuid::new_v4()));
            std::fs::write(&path, document.to_string()).unwrap();
            *TEST_PATH.lock().unwrap() = Some(path.clone());
            *TEST_SOCKET.lock().unwrap() = None;
            *state() = State::default();
            Self(path)
        }
        fn document(&self) -> Value { serde_json::from_str(&std::fs::read_to_string(&self.0).unwrap()).unwrap() }
    }
    impl Drop for Sandbox { fn drop(&mut self) { *TEST_PATH.lock().unwrap() = None; *TEST_SOCKET.lock().unwrap() = None; *state() = State::default(); let _ = std::fs::remove_file(&self.0); } }

    #[tokio::test]
    async fn the_tests_never_use_the_real_socket() {
        let _serial = TEST_SERIAL.lock().await;
        *TEST_SOCKET.lock().unwrap() = None;
        assert!(!socket_path().starts_with("/run"));
        assert!(socket_path().starts_with(std::env::temp_dir()));
        *TEST_SOCKET.lock().unwrap() = None;
    }

    #[test]
    fn colours_are_names_or_hex() {
        assert_eq!(parse_color(" Red ").unwrap(), (255, 0, 0));
        assert_eq!(parse_color("#0af").unwrap(), (0, 170, 255));
        assert_eq!(parse_color("A0B1C2").unwrap(), (160, 177, 194));
        assert_eq!(parse_color("purple").unwrap(), (128, 0, 128));
        assert_eq!(parse_color("pink").unwrap_err(), "Invalid color \"pink\". Use names (black/red/green/blue/...) or hex (#RRGGBB / RRGGBB / #RGB).");
        assert!(parse_color("#12345").is_err() && parse_color("gg0000").is_err() && parse_color("").is_err());
    }

    #[tokio::test]
    async fn init_writes_the_default_strip_and_blacks_it_out() {
        let _serial = TEST_SERIAL.lock().await;
        let sandbox = Sandbox::new(json!({"obs": {}}));
        let daemon = Daemon::start(r#"{"ok":true}"#);
        init().await;
        assert_eq!(sandbox.document()["neopixel"], json!({"tablet_leds": {"gpio": 17, "amount": 2, "heartbeat_index": 1}}));
        assert_eq!(daemon.lines(), [r#"{"command":"set","gpio":17,"color":"black","count":2}"#]);
        assert!(state().configured);
    }

    #[tokio::test]
    async fn colours_are_checked_but_the_original_text_is_sent() {
        let _serial = TEST_SERIAL.lock().await;
        let _sandbox = Sandbox::new(json!({"neopixel": {"strip": {"gpio": 18, "amount": 8}}}));
        let daemon = Daemon::start(r#"{"ok":false,"error":"no hardware"}"#);
        color("strip", &json!("red"), None).await;
        assert!(daemon.lines().is_empty(), "nothing is sent before init");
        init().await;
        daemon.lines();
        color("strip", &json!(" #F00 "), Some(&json!(3))).await;
        color("strip", &json!("blue"), Some(&Value::Null)).await;
        color("strip", &json!("pink"), None).await;
        color("strip", &json!(5), None).await;
        color("strip", &json!("red"), Some(&json!(8))).await;
        color("strip", &json!("red"), Some(&json!("2"))).await;
        color("strip", &json!("red"), Some(&json!(-1))).await;
        color("nobody", &json!("red"), None).await;
        assert_eq!(daemon.lines(), [r#"{"command":"set","gpio":18,"color":" #F00 ","count":8,"index":3}"#, r#"{"command":"set","gpio":18,"color":"blue","count":8}"#]);
    }

    #[tokio::test]
    async fn the_heartbeat_pulses_green_then_black() {
        let _serial = TEST_SERIAL.lock().await;
        let _sandbox = Sandbox::new(json!({"neopixel": {"a": {"gpio": 17, "amount": 4, "heartbeat_index": 2}, "b": {"gpio": 18, "amount": 2, "heartbeat_index": 5}, "c": {"gpio": "x", "amount": 1}}}));
        let daemon = Daemon::start(r#"{"ok":true}"#);
        init().await;
        assert_eq!(state().strips.len(), 3, "the strip with a text gpio is skipped, the default is added");
        daemon.lines();
        pulse_heartbeat().await;
        let lines = daemon.lines();
        let (green, black): (Vec<_>, Vec<_>) = lines.iter().partition(|line| line.contains("green"));
        assert_eq!((green.len(), black.len()), (2, 2), "{lines:?}");
        assert!(lines[0].contains(r#""gpio":17"#) && lines[0].contains(r#""index":2"#) && lines[0].contains("green"), "{lines:?}");
    }

    #[tokio::test]
    async fn without_a_daemon_nothing_fails() {
        let _serial = TEST_SERIAL.lock().await;
        let _sandbox = Sandbox::new(json!({}));
        init().await;
        pulse_heartbeat().await;
        color("tablet_leds", &json!("red"), None).await;
        assert!(send_command(&json!({})).await.is_err());
    }

    #[tokio::test]
    async fn strips_are_added_validated_and_the_default_comes_back() {
        let _serial = TEST_SERIAL.lock().await;
        let sandbox = Sandbox::new(json!({"neopixel": {"tablet_leds": {"gpio": 17, "amount": 2}}}));
        let daemon = Daemon::start(r#"{"ok":true}"#);
        assert_eq!(integrations::add_neopixel("", 1.0, 1.0, None).await.unwrap_err().to_string(), "name is required");
        assert_eq!(integrations::add_neopixel("s", f64::NAN, 1.0, None).await.unwrap_err().to_string(), "gpio is invalid");
        assert_eq!(integrations::add_neopixel("s", -1.0, 1.0, None).await.unwrap_err().to_string(), "gpio is invalid");
        assert_eq!(integrations::add_neopixel("s", 18.0, 0.0, None).await.unwrap_err().to_string(), "amount is invalid");
        assert_eq!(integrations::add_neopixel("s", 18.0, 4.0, Some(4.0)).await.unwrap_err().to_string(), "heartbeat_index is invalid");
        integrations::add_neopixel("strip", 18.0, 4.0, Some(3.0)).await.unwrap();
        integrations::add_neopixel("plain", 19.0, 2.0, None).await.unwrap();
        assert_eq!(sandbox.document()["neopixel"], json!({"tablet_leds": {"gpio": 17, "amount": 2}, "strip": {"gpio": 18, "amount": 4, "heartbeat_index": 3}, "plain": {"gpio": 19, "amount": 2}}));
        integrations::remove_neopixel("tablet_leds").await.unwrap();
        assert!(sandbox.document()["neopixel"].get("tablet_leds").is_none());
        init().await;
        assert_eq!(sandbox.document()["neopixel"]["tablet_leds"], json!({"gpio": 17, "amount": 2, "heartbeat_index": 1}), "the default strip is added again");
        assert_eq!(daemon.lines().len(), 3);
        assert_eq!(integrations::remove_neopixel("").await.unwrap_err().to_string(), "name is required");
    }

    #[test]
    fn the_api_reads_an_index_like_parse_int() {
        assert_eq!((parse_int(&json!("3")), parse_int(&json!("3x")), parse_int(&json!(" 2")), parse_int(&json!("x")), parse_int(&json!(4))), (json!(3), json!(3), json!(2), Value::Null, json!(4)));
    }
}
