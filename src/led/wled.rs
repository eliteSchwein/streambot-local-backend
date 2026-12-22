//! WLED lamps (TS WledHelper `setLedColor`, `api/Wled/*`, WledMacroTask). A lamp is `{ip}` in the
//! `wled` section of `integrations.json`; its colours come from alerts (`wled` controls of an
//! asset) and the `wled` macro channel. The request is WLED's legacy HTTP API (`/win&A=..&R=..`),
//! or a `ps` preset posted to `/json/state`. `get` (not in TS) reads a lamp's state into a variable.
//!
//! Like TS, a control only has the channels `red`, `green`, `blue`, `white`, `effect`,
//! `brightness` (and `preset`): a `color` string of an asset is not turned into channels, so a
//! control that only has a colour switches the lamp to black.
//! Deviation: requests give up after a while (TS `fetch` only had undici's 10 s connect limit).
use crate::{abstracts::{api::{api_error, FnApi}, macro_task::{MacroTask, TaskFuture, Variables}}, config::integrations, internal::log, macros::{self, js}, server::apis::register};
use serde_json::{json, Value};
use std::{sync::LazyLock, time::Duration};

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder().connect_timeout(Duration::from_secs(10)).timeout(Duration::from_secs(30)).build().unwrap_or_default()
});

/// A JS number as text (`NaN` and `Infinity` too).
fn show(value: f64) -> String {
    if value.is_nan() { "NaN".into() } else if value.is_infinite() { if value > 0.0 { "Infinity".into() } else { "-Infinity".into() } } else { js::to_string(&js::number(value)) }
}

/// `Number(control[key] ?? fallback)`.
fn channel(control: &Value, key: &str, fallback: f64) -> f64 {
    control.get(key).filter(|value| !value.is_null()).map_or(fallback, js::to_number)
}

/// TS `hasPreset`: set, and not blank.
fn preset_of(control: &Value) -> Option<Value> {
    let preset = control.get("preset").filter(|value| !value.is_null())?;
    let text = js::to_string(preset);
    if text.trim().is_empty() { return None; }
    Some(if preset.is_number() { preset.clone() } else { json!(text.trim()) })
}

fn status_text(response: &reqwest::Response) -> String {
    let status = response.status();
    format!("{} {}", status.as_u16(), status.canonical_reason().unwrap_or(""))
}

fn describe(error: reqwest::Error) -> String { error.without_url().to_string() }

/// TS `setLedColor()` without controls (after the manual theme colour is reset): it only logs.
pub fn reset() { log::regular("no wled controls"); }

/// TS `setLedColor`: `{lampName: control}`; every lamp one after the other.
pub async fn set_led_color(controls: &Value) {
    let Some(controls) = controls.as_object().filter(|controls| !controls.is_empty()) else { return log::regular("no wled controls") };
    let lamps = integrations::section("wled").await;
    for (name, control) in controls {
        let Some(ip) = lamps.get(name).and_then(|lamp| lamp.get("ip")).filter(|ip| js::truthy(ip)).map(js::to_string) else {
            log::warn(&format!("unknown wled device \"{name}\""));
            continue;
        };
        let control = if control.is_null() { json!({}) } else { control.clone() };
        let base = format!("http://{ip}");

        if let Some(preset) = preset_of(&control) {
            let url = format!("{base}/json/state");
            log::regular(&format!("updating wled \"{name}\" via preset"));
            log::regular(&format!("  address : {ip}"));
            log::regular(&format!("  preset  : {}", js::to_string(&preset)));
            log::regular(&format!("  request : POST {url}"));
            match CLIENT.post(&url).json(&json!({"ps": preset})).send().await {
                Ok(response) if !response.status().is_success() => log::warn(&format!("wled \"{name}\" preset responded with {}", status_text(&response))),
                Ok(_) => log::regular(&format!("wled \"{name}\" preset applied successfully")),
                Err(error) => { log::warn(&format!("failed to apply wled preset \"{name}\" ({ip})")); log::warn(&describe(error)); }
            }
            continue;
        }

        let (brightness, red, green, blue, white, effect) = (channel(&control, "brightness", 255.0), channel(&control, "red", 0.0), channel(&control, "green", 0.0),
            channel(&control, "blue", 0.0), channel(&control, "white", 0.0), channel(&control, "effect", 0.0));
        let (brightness, red, green, blue, white, effect) = (show(brightness), show(red), show(green), show(blue), show(white), show(effect));
        let url = format!("{base}/win&A={brightness}&R={red}&G={green}&B={blue}&W={white}&FX={effect}");
        log::regular(&format!("updating wled \"{name}\""));
        log::regular(&format!("  address    : {ip}"));
        log::regular(&format!("  brightness : {brightness}"));
        log::regular(&format!("  color      : R={red} G={green} B={blue} W={white}"));
        log::regular(&format!("  effect     : {effect}"));
        log::regular(&format!("  request    : {url}"));
        match CLIENT.get(&url).send().await {
            Ok(response) if !response.status().is_success() => log::warn(&format!("wled \"{name}\" responded with {}", status_text(&response))),
            Ok(_) => log::regular(&format!("wled \"{name}\" updated successfully")),
            Err(error) => { log::warn(&format!("failed to update wled \"{name}\" ({ip})")); log::warn(&describe(error)); }
        }
    }
}

/// The state of a lamp for macros: the channels carry the names `custom` takes (`brightness` is 0
/// while the lamp is off, `preset` is null without an active one), `state` is WLED's own answer.
/// The colour and effect are those of the main segment.
fn describe_state(name: &str, ip: &str, state: Value) -> Value {
    let on = state["on"].as_bool().unwrap_or(false);
    let segment = &state["seg"][state["mainseg"].as_u64().unwrap_or(0) as usize];
    let color = |index: usize| segment["col"][0][index].as_u64().unwrap_or(0);
    json!({
        "ok": true, "name": name, "ip": ip, "on": on,
        "brightness": if on { state["bri"].as_u64().unwrap_or(0) } else { 0 },
        "red": color(0), "green": color(1), "blue": color(2), "white": color(3),
        "effect": segment["fx"].as_u64().unwrap_or(0),
        "preset": state["ps"].as_i64().filter(|preset| *preset > 0),
        "state": state,
    })
}

/// Reads the current state of a lamp from `/json/state`.
async fn fetch_state(name: &str) -> anyhow::Result<Value> {
    let lamps = integrations::section("wled").await;
    let ip = lamps.get(name).and_then(|lamp| lamp.get("ip")).filter(|ip| js::truthy(ip)).map(js::to_string)
        .ok_or_else(|| anyhow::anyhow!("unknown wled device \"{name}\""))?;
    let response = CLIENT.get(format!("http://{ip}/json/state")).send().await.map_err(|error| anyhow::anyhow!(describe(error)))?;
    if !response.status().is_success() { anyhow::bail!("wled \"{name}\" responded with {}", status_text(&response)); }
    let state: Value = response.json().await.map_err(|error| anyhow::anyhow!(describe(error)))?;
    if !state["seg"].is_array() { anyhow::bail!("wled \"{name}\" sent no state"); }
    Ok(describe_state(name, &ip, state))
}

struct WledMacroTask;
impl MacroTask for WledMacroTask {
    fn channel(&self) -> &'static str { "wled" }
    fn handle<'a>(&'a self, method: &'a str, data: Value, variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            log::regular(&format!("trigger wled: {method}"));
            let name = data.get("name").filter(|name| js::truthy(name)).map(js::to_string);
            match method {
                "custom" => match name { Some(name) => set_led_color(&json!({name: data})).await, None => log::warn("wled custom requires name") },
                "off" => match name {
                    Some(name) => set_led_color(&json!({name: {"red": 0, "green": 0, "blue": 0, "white": 0, "brightness": 0, "effect": 0}})).await,
                    None => log::warn("wled off requires name"),
                },
                "get" => {
                    let Some(name) = name else { log::warn("wled get requires name"); return Ok(()) };
                    let key = Some(text(&data, "key")).filter(|key| !key.is_empty()).unwrap_or_else(|| "wled_state".into());
                    let result = match fetch_state(&name).await {
                        Ok(state) => { log::regular(&format!("wled get {key}: state of \"{name}\" loaded")); state }
                        Err(error) => {
                            log::warn(&format!("failed to get the state of wled \"{name}\": {error}"));
                            json!({"ok": false, "name": name, "error": error.to_string()})
                        }
                    };
                    variables.set(key, result);
                }
                other => log::warn(&format!("invalid wled method: {other}")),
            }
            Ok(())
        })
    }
}

pub fn register_task() { macros::register_task(WledMacroTask); }

fn text(data: &Value, key: &str) -> String { data.get(key).filter(|value| !value.is_null()).map(js::to_string).unwrap_or_default().trim().to_owned() }

pub fn register_apis() -> Result<(), String> {
    register(FnApi::post("wled/add", "wled_add", |data| async move {
        match crate::integrations::add_wled(&text(&data, "name"), &text(&data, "ip")).await { Ok(()) => json!({"status": "okay"}), Err(error) => api_error(error) }
    }))?;
    register(FnApi::post("wled/remove", "wled_remove", |data| async move {
        match crate::integrations::remove_wled(&text(&data, "name")).await { Ok(()) => json!({"status": "okay"}), Err(error) => api_error(error) }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::integrations::{TEST_PATH, TEST_SERIAL};
    use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::TcpListener};

    /// A lamp: records the head and body of each request and answers `status`.
    async fn lamp(status: u16) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) { lamp_with(status, "").await }

    async fn lamp_with(status: u16, answer: &'static str) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                let recorded = recorded.clone();
                tokio::spawn(async move {
                    let mut data = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        let Ok(read) = socket.read(&mut chunk).await else { return };
                        if read == 0 { break; }
                        data.extend_from_slice(&chunk[..read]);
                        let text = String::from_utf8_lossy(&data).into_owned();
                        if let Some(end) = text.find("\r\n\r\n") {
                            let length = text[..end].lines().find_map(|line| line.to_lowercase().strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok())).unwrap_or(0);
                            if data.len() >= end + 4 + length { break; }
                        }
                    }
                    let text = String::from_utf8_lossy(&data).into_owned();
                    let line = text.lines().next().unwrap_or("").to_owned();
                    let body = text.split("\r\n\r\n").nth(1).unwrap_or("").to_owned();
                    recorded.lock().unwrap().push(if body.is_empty() { line } else { format!("{line} {body}") });
                    let _ = socket.write_all(format!("HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}", answer.len()).as_bytes()).await;
                });
            }
        });
        (address, seen)
    }

    struct Sandbox(std::path::PathBuf);
    impl Sandbox {
        fn new(document: Value) -> Self {
            let path = std::env::temp_dir().join(format!("streambot-wled-doc-{}.json", uuid::Uuid::new_v4()));
            std::fs::write(&path, document.to_string()).unwrap();
            *TEST_PATH.lock().unwrap() = Some(path.clone());
            Self(path)
        }
    }
    impl Drop for Sandbox { fn drop(&mut self) { *TEST_PATH.lock().unwrap() = None; let _ = std::fs::remove_file(&self.0); } }

    #[test]
    fn numbers_print_like_javascript() {
        assert_eq!((show(255.0), show(1.5), show(f64::NAN), show(f64::INFINITY)), ("255".into(), "1.5".into(), "NaN".into(), "Infinity".into()));
        assert_eq!(channel(&json!({"red": "12"}), "red", 0.0), 12.0);
        assert_eq!(channel(&json!({"red": null}), "red", 7.0), 7.0);
        assert!(channel(&json!({"red": "x"}), "red", 0.0).is_nan());
        assert_eq!((preset_of(&json!({"preset": " 3 "})), preset_of(&json!({"preset": 4})), preset_of(&json!({"preset": "  "})), preset_of(&json!({"preset": null}))), (Some(json!("3")), Some(json!(4)), None, None));
    }

    #[tokio::test]
    async fn colours_go_out_as_the_legacy_request_and_presets_as_a_post() {
        let _serial = TEST_SERIAL.lock().await;
        let (address, seen) = lamp(200).await;
        let _sandbox = Sandbox::new(json!({"wled": {"desk": {"ip": address}}}));
        set_led_color(&json!({"desk": {"red": 255, "green": "128", "blue": null, "effect": 3}, "ghost": {"red": 1}})).await;
        set_led_color(&json!({"desk": {"preset": " 5 ", "red": 9}})).await;
        set_led_color(&json!({"desk": {"preset": 2}})).await;
        set_led_color(&json!({"desk": null})).await;
        set_led_color(&json!({})).await;
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen, ["GET /win&A=255&R=255&G=128&B=0&W=0&FX=3 HTTP/1.1", r#"POST /json/state HTTP/1.1 {"ps":"5"}"#, r#"POST /json/state HTTP/1.1 {"ps":2}"#, "GET /win&A=255&R=0&G=0&B=0&W=0&FX=0 HTTP/1.1"]);
    }

    #[tokio::test]
    async fn the_off_and_custom_methods_of_the_macro_channel() {
        let _serial = TEST_SERIAL.lock().await;
        let (address, seen) = lamp(500).await;
        let _sandbox = Sandbox::new(json!({"wled": {"desk": {"ip": address}}}));
        let task = WledMacroTask;
        let variables = Variables::default();
        task.handle("off", json!({"name": "desk"}), &variables).await.unwrap();
        task.handle("custom", json!({"name": "desk", "red": 10, "brightness": 20}), &variables).await.unwrap();
        task.handle("custom", json!({}), &variables).await.unwrap();
        task.handle("blink", json!({"name": "desk"}), &variables).await.unwrap();
        assert_eq!(seen.lock().unwrap().clone(), ["GET /win&A=0&R=0&G=0&B=0&W=0&FX=0 HTTP/1.1", "GET /win&A=20&R=10&G=0&B=0&W=0&FX=0 HTTP/1.1"]);
    }

    #[test]
    fn a_state_becomes_the_channels_of_its_main_segment() {
        let state = json!({"on": false, "bri": 90, "ps": -1, "mainseg": 1, "seg": [{"fx": 1, "col": [[9, 9, 9]]}, {"fx": 7, "col": [[1, 2, 3], [4, 4, 4]]}]});
        assert_eq!(describe_state("desk", "10.0.0.2", state.clone()), json!({"ok": true, "name": "desk", "ip": "10.0.0.2", "on": false, "brightness": 0,
            "red": 1, "green": 2, "blue": 3, "white": 0, "effect": 7, "preset": null, "state": state}));
        let empty = describe_state("desk", "10.0.0.2", json!({"on": true, "bri": 5, "ps": 3, "seg": []}));
        assert_eq!((&empty["brightness"], &empty["red"], &empty["preset"]), (&json!(5), &json!(0), &json!(3)));
    }

    #[tokio::test]
    async fn get_stores_the_state_of_a_lamp_and_custom_takes_it_back() {
        let _serial = TEST_SERIAL.lock().await;
        let (address, seen) = lamp_with(200, r#"{"on":true,"bri":120,"ps":-1,"mainseg":0,"seg":[{"fx":4,"col":[[255,115,0,60]]}]}"#).await;
        let _sandbox = Sandbox::new(json!({"wled": {"desk": {"ip": address}}}));
        let variables = Variables::default();
        WledMacroTask.handle("get", json!({"name": "desk", "key": "before"}), &variables).await.unwrap();
        WledMacroTask.handle("get", json!({"name": "desk", "key": " "}), &variables).await.unwrap();
        WledMacroTask.handle("get", json!({"key": "nameless"}), &variables).await.unwrap();
        let before = variables.get("before").unwrap();
        assert_eq!((&before["ok"], &before["ip"], &before["state"]["bri"]), (&json!(true), &json!(address), &json!(120)));
        assert_eq!(variables.get("wled_state").as_ref(), Some(&before));
        assert_eq!(variables.get("nameless"), None);
        WledMacroTask.handle("custom", before, &variables).await.unwrap();
        assert_eq!(seen.lock().unwrap().clone(), ["GET /json/state HTTP/1.1", "GET /json/state HTTP/1.1", "GET /win&A=120&R=255&G=115&B=0&W=60&FX=4 HTTP/1.1"]);
    }

    #[tokio::test]
    async fn a_failed_get_is_stored_as_not_ok() {
        let _serial = TEST_SERIAL.lock().await;
        let (broken, _) = lamp(500).await;
        let (html, _) = lamp_with(200, "<html>").await;
        let (other, _) = lamp_with(200, "{}").await;
        let _sandbox = Sandbox::new(json!({"wled": {"broken": {"ip": broken}, "html": {"ip": html}, "other": {"ip": other}, "gone": {"ip": "127.0.0.1:1"}}}));
        for name in ["broken", "html", "other", "gone", "ghost"] {
            let variables = Variables::default();
            WledMacroTask.handle("get", json!({"name": name, "key": "lamp"}), &variables).await.unwrap();
            let stored = variables.get("lamp").unwrap();
            assert_eq!((&stored["ok"], &stored["name"]), (&json!(false), &json!(name)));
            assert!(stored["error"].as_str().is_some_and(|error| !error.is_empty()), "{name}");
        }
    }

    #[tokio::test]
    async fn lamps_are_added_and_removed_in_the_integrations() {
        let _serial = TEST_SERIAL.lock().await;
        let sandbox = Sandbox::new(json!({"obs": {"default": {"ip": "keep"}}}));
        assert_eq!(crate::integrations::add_wled("", "1.2.3.4").await.unwrap_err().to_string(), "name is required");
        assert_eq!(crate::integrations::add_wled("desk", "").await.unwrap_err().to_string(), "ip is required");
        crate::integrations::add_wled("desk", "http://192.168.0.5/").await.unwrap();
        crate::integrations::add_wled("tv", "wss://tv.local//").await.unwrap();
        let document: Value = serde_json::from_str(&std::fs::read_to_string(&sandbox.0).unwrap()).unwrap();
        assert_eq!((document["wled"].clone(), document["obs"]["default"]["ip"].clone()), (json!({"desk": {"ip": "192.168.0.5"}, "tv": {"ip": "tv.local"}}), json!("keep")));
        crate::integrations::remove_wled("desk").await.unwrap();
        crate::integrations::remove_wled("nobody").await.unwrap();
        assert_eq!(integrations::section("wled").await, json!({"tv": {"ip": "tv.local"}}));
        assert_eq!(crate::integrations::remove_wled("").await.unwrap_err().to_string(), "name is required");
    }
}
