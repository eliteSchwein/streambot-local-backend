//! NeoPixel panel APIs and macro channel. Rust owns each strip's RGB frame and sends it
//! through Raspberry Pi RP1 PIO or an explicitly configured Linux SPI device.
mod hardware;
#[cfg_attr(test, allow(dead_code))]
mod rp1;

use crate::{abstracts::{api::{api_error, FnApi}, macro_task::{MacroTask, TaskFuture, Variables}}, integrations, internal::{log, runtime}, macros::{self, js}, server::apis::register};
use hardware::{Device, Target};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Mutex, time::Duration};

type Rgb = (u8, u8, u8);
const BLACK: Rgb = (0, 0, 0);
pub(crate) const MAX_PIXELS: usize = 4096;

const NAMED_COLORS: [(&str, &str); 10] = [("black", "#000000"), ("red", "#ff0000"), ("green", "#00ff00"), ("blue", "#0000ff"), ("white", "#ffffff"),
    ("yellow", "#ffff00"), ("cyan", "#00ffff"), ("magenta", "#ff00ff"), ("orange", "#ffa500"), ("purple", "#800080")];

/// TS `parseColor`: a name or hex (`#RRGGBB`, `RRGGBB`, `#RGB`).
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

#[derive(Clone)]
struct Strip {
    name: String,
    target: Target,
    amount: usize,
    heartbeat: Option<usize>,
}

impl Strip {
    fn from_config(name: String, config: &Value) -> Result<Self, String> {
        let amount = index_value(&config["amount"]).filter(|&amount| (1..=MAX_PIXELS).contains(&amount))
            .ok_or_else(|| format!("amount must be between 1 and {MAX_PIXELS}"))?;
        let target = match config.get("spi_device") {
            Some(path) if !path.is_null() => Target::spi(path.as_str().unwrap_or_default())?,
            _ => {
                let gpio = index_value(&config["gpio"]).filter(|&gpio| gpio < 28)
                    .ok_or_else(|| "RP1 GPIO must be between 0 and 27".to_owned())?;
                Target::Pio(gpio as u16)
            }
        };
        let heartbeat = index_value(&config["heartbeat_index"]).filter(|&index| index < amount);
        Ok(Self { name, target, amount, heartbeat })
    }
}

struct Output {
    device: Device,
    pixels: Vec<Rgb>,
}

#[derive(Default)]
struct State {
    strips: Vec<Strip>,
    outputs: HashMap<Target, Output>,
    stopping: bool,
}

impl State {
    fn set(&mut self, strip: &Strip, color: Rgb, index: usize) -> anyhow::Result<()> {
        if self.stopping { return Ok(()); }
        let output = match self.outputs.entry(strip.target.clone()) {
            std::collections::hash_map::Entry::Occupied(output) => output.into_mut(),
            std::collections::hash_map::Entry::Vacant(slot) => slot.insert(Output {
                device: Device::open(&strip.target)?,
                pixels: Vec::new(),
            }),
        };
        // Black out the old tail if the configured length shrinks. Keep the previous
        // frame if the hardware rejects an update so a later indexed write can retry.
        let mut pixels = if output.pixels.len() == strip.amount {
            output.pixels.clone()
        } else {
            vec![BLACK; output.pixels.len().max(strip.amount)]
        };
        pixels[index..strip.amount].fill(color);
        output.device.write(&pixels)?;
        pixels.truncate(strip.amount);
        output.pixels = pixels;
        Ok(())
    }

    fn set_logged(&mut self, strip: &Strip, color: Rgb, index: usize) {
        if let Err(error) = self.set(strip, color, index) {
            log::debug(&format!("neopixel {}: {error:#}", strip.name));
        }
    }

    fn replace(&mut self, strips: Vec<Strip>) {
        if self.stopping { return; }
        self.outputs.retain(|target, output| {
            if strips.iter().any(|strip| &strip.target == target) { return true; }
            let _ = output.device.write(&vec![BLACK; output.pixels.len()]);
            false
        });
        for strip in &strips { self.set_logged(strip, BLACK, 0); }
        self.strips = strips;
    }

    fn heartbeat(&mut self, color: Rgb) {
        for strip in self.strips.clone() {
            if let Some(index) = strip.heartbeat { self.set_logged(&strip, color, index); }
        }
    }
}

static STATE: std::sync::LazyLock<Mutex<State>> = std::sync::LazyLock::new(|| Mutex::new(State::default()));
static INIT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn update_state(update: impl FnOnce(&mut State) + Send + 'static) {
    if let Err(error) = tokio::task::spawn_blocking(move || {
        update(&mut STATE.lock().unwrap_or_else(|error| error.into_inner()));
    }).await {
        log::warn(&format!("neopixel worker failed: {error}"));
    }
}

fn index_value(value: &Value) -> Option<usize> {
    let number = value.as_f64()?;
    (number >= 0.0 && number <= u32::MAX as f64 && number.fract() == 0.0).then_some(number as usize)
}

/// TS `initNeopixels`: read the strips and set them to black.
pub async fn init() {
    let _init = INIT.lock().await;
    log::regular("init neopixels");
    let strips = integrations::ensure_default_neopixel().await.into_iter().filter_map(|(name, config)| {
        match Strip::from_config(name.clone(), &config) {
            Ok(strip) => Some(strip),
            Err(error) => {
                log::warn(&format!("invalid neopixel strip {name}: {error}"));
                None
            }
        }
    }).collect();
    update_state(|state| state.replace(strips)).await;
}

pub async fn color(name: &str, color: &Value, index: Option<&Value>) {
    let Some(text) = color.as_str() else { return log::warn("Parsing LED color failed: input.trim is not a function") };
    let rgb = match parse_color(text) {
        Ok(rgb) => rgb,
        Err(message) => return log::warn(&format!("Parsing LED color failed: {message}")),
    };
    let index = index.filter(|index| !index.is_null()).cloned();
    let name = name.to_owned();
    update_state(move |state| {
        let Some(strip) = state.strips.iter().find(|strip| strip.name == name).cloned() else {
            return log::warn(&format!("Unknown neopixel strip \"{name}\"."));
        };
        let start = match &index {
            None => 0,
            Some(index) => match index_value(index).filter(|&index| index < strip.amount) {
                Some(index) => index,
                None => return log::warn(&format!("index out of range: {} (0..{})", js::to_string(index), strip.amount - 1)),
            }
        };
        state.set_logged(&strip, rgb, start);
    }).await;
}

/// The heartbeat lights the configured index through the end of the strip for 25 ms.
async fn pulse_heartbeat() {
    update_state(|state| state.heartbeat((0, 255, 0))).await;
    tokio::time::sleep(Duration::from_millis(25)).await;
    update_state(|state| state.heartbeat(BLACK)).await;
}

pub fn start_heartbeat() -> tokio::task::JoinHandle<()> {
    runtime::spawn(async {
        let period = Duration::from_secs(15);
        let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            pulse_heartbeat().await;
        }
    })
}

pub async fn shutdown() {
    update_state(|state| {
        state.replace(Vec::new());
        state.stopping = true;
    }).await;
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
    use hardware::FRAMES;
    use std::path::PathBuf;

    struct Sandbox(PathBuf);

    impl Sandbox {
        fn new(document: Value) -> Self {
            let path = std::env::temp_dir().join(format!("streambot-neopixel-doc-{}.json", uuid::Uuid::new_v4()));
            std::fs::write(&path, document.to_string()).unwrap();
            *TEST_PATH.lock().unwrap() = Some(path.clone());
            *STATE.lock().unwrap() = State::default();
            frames();
            Self(path)
        }

        fn document(&self) -> Value {
            serde_json::from_str(&std::fs::read_to_string(&self.0).unwrap()).unwrap()
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            *TEST_PATH.lock().unwrap() = None;
            *STATE.lock().unwrap() = State::default();
            frames();
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn frames() -> Vec<(Target, Vec<Rgb>)> {
        std::mem::take(&mut *FRAMES.lock().unwrap())
    }

    #[test]
    fn colours_are_names_or_hex() {
        assert_eq!(parse_color(" Red ").unwrap(), (255, 0, 0));
        assert_eq!(parse_color("#0af").unwrap(), (0, 170, 255));
        assert_eq!(parse_color("A0B1C2").unwrap(), (160, 177, 194));
        assert_eq!(parse_color("purple").unwrap(), (128, 0, 128));
        assert!(parse_color("#12345").is_err() && parse_color("gg0000").is_err() && parse_color("").is_err());
    }

    #[tokio::test]
    async fn init_writes_the_default_strip_and_blacks_it_out() {
        let _serial = TEST_SERIAL.lock().await;
        let sandbox = Sandbox::new(json!({"obs": {}}));
        init().await;
        assert_eq!(sandbox.document()["neopixel"], json!({"tablet_leds": {"gpio":17, "amount":2, "heartbeat_index":1}}));
        assert_eq!(frames(), [(Target::Pio(17), vec![BLACK; 2])]);
    }

    #[tokio::test]
    async fn indexed_updates_preserve_the_prefix_on_both_outputs() {
        let _serial = TEST_SERIAL.lock().await;
        let _sandbox = Sandbox::new(json!({"neopixel": {
            "tablet_leds": {"gpio":17, "amount":3},
            "other": {"gpio":97, "amount":3, "spi_device":"/dev/spidev3.0"}
        }}));
        color("tablet_leds", &json!("red"), None).await;
        assert!(frames().is_empty());
        init().await;
        frames();

        let blue = (0, 0, 255);
        let red = (255, 0, 0);
        for strip in ["tablet_leds", "other"] {
            color(strip, &json!("blue"), Some(&Value::Null)).await;
            color(strip, &json!(" #F00 "), Some(&json!(1))).await;
            color(strip, &json!("pink"), None).await;
            color(strip, &json!("red"), Some(&json!(3))).await;
            color(strip, &json!("red"), Some(&json!("2"))).await;
        }
        let spi = Target::Spi("/dev/spidev3.0".into());
        assert_eq!(frames(), [
            (Target::Pio(17), vec![blue; 3]),
            (Target::Pio(17), vec![blue, red, red]),
            (spi.clone(), vec![blue; 3]),
            (spi, vec![blue, red, red]),
        ]);
    }

    #[tokio::test]
    async fn heartbeat_uses_the_index_and_shutdown_clears_the_strip() {
        let _serial = TEST_SERIAL.lock().await;
        let _sandbox = Sandbox::new(json!({"neopixel": {"tablet_leds": {"gpio":17, "amount":3, "heartbeat_index":1}}}));
        init().await;
        color("tablet_leds", &json!("red"), None).await;
        frames();
        pulse_heartbeat().await;
        let red = (255, 0, 0);
        let green = (0, 255, 0);
        assert_eq!(frames(), [
            (Target::Pio(17), vec![red, green, green]),
            (Target::Pio(17), vec![red, BLACK, BLACK]),
        ]);
        shutdown().await;
        assert_eq!(frames(), [(Target::Pio(17), vec![BLACK; 3])]);
        color("tablet_leds", &json!("green"), None).await;
        assert!(frames().is_empty());
    }

    #[tokio::test]
    async fn editing_preserves_the_spi_device_and_removing_a_strip_clears_it() {
        let _serial = TEST_SERIAL.lock().await;
        let sandbox = Sandbox::new(json!({"neopixel": {"tablet_leds": {
            "gpio":97, "amount":2, "spi_device":"/dev/spidev3.0"
        }}}));
        init().await;
        assert_eq!(integrations::add_neopixel("s", 18.0, 4.0, Some(4.0)).await.unwrap_err().to_string(), "heartbeat_index is invalid");
        integrations::add_neopixel("tablet_leds", 97.0, 1.0, Some(0.0)).await.unwrap();
        assert_eq!(sandbox.document()["neopixel"]["tablet_leds"]["spi_device"], "/dev/spidev3.0");
        frames();
        init().await;
        let spi = Target::Spi("/dev/spidev3.0".into());
        assert_eq!(frames(), [(spi.clone(), vec![BLACK; 2])]);

        integrations::remove_neopixel("tablet_leds").await.unwrap();
        init().await;
        assert_eq!(sandbox.document()["neopixel"]["tablet_leds"], json!({"gpio":17, "amount":2, "heartbeat_index":1}));
        assert_eq!(frames(), [(spi, vec![BLACK]), (Target::Pio(17), vec![BLACK; 2])]);
    }

    #[test]
    fn the_api_reads_an_index_like_parse_int() {
        assert_eq!((parse_int(&json!("3")), parse_int(&json!("3x")), parse_int(&json!(" 2")), parse_int(&json!("x")), parse_int(&json!(4))),
            (json!(3), json!(3), json!(2), Value::Null, json!(4)));
    }
}
