//! `channel: color_converter` (TS ColorConverterMacroTask): converts between hex, dec, rgb and
//! hsv text/number formats and stores the result in `key`.
use super::{js, template};
use crate::{abstracts::macro_task::{MacroTask, TaskFuture, Variables}, internal::log};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Format { Hex, Dec, Rgb, Hsv }

#[derive(Clone, Copy, PartialEq, Debug)]
struct Rgb { r: u32, g: u32, b: u32 }

impl Format {
    fn name(self) -> &'static str { match self { Self::Hex => "hex", Self::Dec => "dec", Self::Rgb => "rgb", Self::Hsv => "hsv" } }
}

static COLOR_PREFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(rgb|hsv)\s*\(").unwrap());
static LIST_SEPARATOR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\s,;]+").unwrap());

fn format_of(value: &str) -> Option<Format> {
    match value.trim().to_lowercase().as_str() { "hex" => Some(Format::Hex), "dec" => Some(Format::Dec), "rgb" => Some(Format::Rgb), "hsv" => Some(Format::Hsv), _ => None }
}

fn display(value: Option<&Value>) -> String { value.filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default() }

/// JS `Math.round`.
fn round(value: f64) -> f64 { (value + 0.5).floor() }

fn number_list(value: &Value, keys: &[&str]) -> Option<Vec<f64>> {
    let numbers: Vec<f64> = match value {
        Value::Array(list) => list.iter().take(keys.len()).map(js::to_number).collect(),
        Value::Object(map) => keys.iter().map(|key| map.get(*key).map_or(f64::NAN, js::to_number)).collect(),
        other => {
            let text = display(Some(other)).trim().to_owned();
            if text.is_empty() { return None; }
            let without_prefix = COLOR_PREFIX.replace(&text, "");
            let cleaned = without_prefix.strip_suffix(')').unwrap_or(&without_prefix).trim();
            LIST_SEPARATOR.split(cleaned).filter(|part| !part.is_empty()).take(keys.len()).map(|part| js::to_number(&Value::String(part.into()))).collect()
        }
    };
    (numbers.len() == keys.len() && numbers.iter().all(|n| n.is_finite())).then_some(numbers)
}

fn from_packed(value: u32) -> Rgb { Rgb { r: (value >> 16) & 0xff, g: (value >> 8) & 0xff, b: value & 0xff } }

fn parse_hex(value: &Value) -> Option<Rgb> {
    let text = display(Some(value));
    let text = text.trim();
    let text = text.strip_prefix('#').unwrap_or(text);
    let text = if text.len() >= 2 && text[..2].eq_ignore_ascii_case("0x") { &text[2..] } else { text };
    let digits = if text.len() == 3 && text.bytes().all(|b| b.is_ascii_hexdigit()) { text.chars().flat_map(|c| [c, c]).collect() } else { text.to_owned() };
    if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) { return None; }
    u32::from_str_radix(&digits, 16).ok().map(from_packed)
}

fn parse_dec(value: &Value) -> Option<Rgb> {
    let numeric = match value { Value::Number(number) => number.as_f64()?, other => js::to_number(&Value::String(display(Some(other)).trim().to_owned())) };
    (numeric.is_finite() && numeric.fract() == 0.0 && (0.0..=16_777_215.0).contains(&numeric)).then(|| from_packed(numeric as u32))
}

fn parse_rgb(value: &Value) -> Option<Rgb> {
    let parts = number_list(value, &["r", "g", "b"])?;
    if parts.iter().any(|component| !(0.0..=255.0).contains(component)) { return None; }
    Some(Rgb { r: round(parts[0]) as u32, g: round(parts[1]) as u32, b: round(parts[2]) as u32 })
}

fn hsv_to_rgb(h: f64, s: f64, v: f64) -> Rgb {
    let hue = ((h % 360.0) + 360.0) % 360.0;
    let (saturation, value) = (s.clamp(0.0, 100.0) / 100.0, v.clamp(0.0, 100.0) / 100.0);
    let chroma = value * saturation;
    let section = hue / 60.0;
    let x = chroma * (1.0 - ((section % 2.0) - 1.0).abs());
    let (red, green, blue) = match section {
        s if s < 1.0 => (chroma, x, 0.0),
        s if s < 2.0 => (x, chroma, 0.0),
        s if s < 3.0 => (0.0, chroma, x),
        s if s < 4.0 => (0.0, x, chroma),
        s if s < 5.0 => (x, 0.0, chroma),
        _ => (chroma, 0.0, x),
    };
    let matched = value - chroma;
    let channel = |part: f64| round((part + matched) * 255.0) as u32;
    Rgb { r: channel(red), g: channel(green), b: channel(blue) }
}

fn parse_hsv(value: &Value) -> Option<Rgb> {
    let parts = number_list(value, &["h", "s", "v"])?;
    let (h, s, v) = (parts[0], parts[1], parts[2]);
    if !(0.0..=360.0).contains(&h) || !(0.0..=100.0).contains(&s) || !(0.0..=100.0).contains(&v) { return None; }
    Some(hsv_to_rgb(h, s, v))
}

fn rgb_to_hsv(color: Rgb) -> (f64, f64, f64) {
    let (red, green, blue) = (f64::from(color.r) / 255.0, f64::from(color.g) / 255.0, f64::from(color.b) / 255.0);
    let max = red.max(green).max(blue);
    let delta = max - red.min(green).min(blue);
    let mut h = if delta == 0.0 { 0.0 }
        else if max == red { 60.0 * (((green - blue) / delta) % 6.0) }
        else if max == green { 60.0 * (((blue - red) / delta) + 2.0) }
        else { 60.0 * (((red - green) / delta) + 4.0) };
    if h < 0.0 { h += 360.0; }
    let s = if max == 0.0 { 0.0 } else { (delta / max) * 100.0 };
    let two = |value: f64| round(value * 100.0) / 100.0;
    (two(h), two(s), two(max * 100.0))
}

fn parse(format: Format, value: &Value) -> Option<Rgb> {
    match format { Format::Hex => parse_hex(value), Format::Dec => parse_dec(value), Format::Rgb => parse_rgb(value), Format::Hsv => parse_hsv(value) }
}

fn render(format: Format, color: Rgb) -> Value {
    match format {
        Format::Hex => Value::String(format!("#{:02X}{:02X}{:02X}", color.r, color.g, color.b)),
        Format::Dec => Value::from((color.r << 16) + (color.g << 8) + color.b),
        Format::Rgb => Value::String(format!("{}, {}, {}", color.r, color.g, color.b)),
        Format::Hsv => {
            let (h, s, v) = rgb_to_hsv(color);
            let text = |n: f64| template::format_number(n);
            Value::String(format!("{}, {}, {}", text(h), text(s), text(v)))
        }
    }
}

pub struct ColorConverterMacroTask;
impl MacroTask for ColorConverterMacroTask {
    fn channel(&self) -> &'static str { "color_converter" }
    fn handle<'a>(&'a self, method: &'a str, data: Value, variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            let from = format_of(&data.get("from").filter(|v| !v.is_null()).map_or_else(|| method.to_owned(), js::to_string));
            let to = format_of(&display(data.get("to")));
            let Some(from) = from else { log::warn("color_converter requires from: hex, dec, rgb or hsv"); return Ok(()); };
            let Some(to) = to else { log::warn("color_converter requires to: hex, dec, rgb or hsv"); return Ok(()); };
            let Some(key) = data.get("key").filter(|key| js::truthy(key)).map(js::to_string) else { log::warn("color_converter requires key"); return Ok(()); };
            let Some(value) = data.get("value").filter(|v| !v.is_null()) else { log::warn("color_converter requires value"); return Ok(()); };
            let value = match value { Value::String(text) => Value::String(template::fill(text, &variables.to_value())), other => other.clone() };
            let Some(color) = parse(from, &value) else { log::warn(&format!("color_converter invalid {} value", from.name())); return Ok(()); };
            let result = render(to, color);
            log::regular(&format!("color_converter {} -> {}: {key}={}", from.name(), to.name(), js::to_string(&result)));
            variables.set(key, result);
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn convert(from: Format, to: Format, value: Value) -> Option<Value> { parse(from, &value).map(|color| render(to, color)) }

    #[test]
    fn hex_to_everything() {
        assert_eq!(convert(Format::Hex, Format::Rgb, json!("#FF8000")), Some(json!("255, 128, 0")));
        assert_eq!(convert(Format::Hex, Format::Rgb, json!("0xf80")), Some(json!("255, 136, 0")));
        assert_eq!(convert(Format::Hex, Format::Dec, json!("ff8000")), Some(json!(16744448)));
        assert_eq!(convert(Format::Hex, Format::Hsv, json!("#FF8000")), Some(json!("30.12, 100, 100")));
        assert_eq!(convert(Format::Hex, Format::Hex, json!("#12")), None);
    }

    #[test]
    fn dec_rgb_and_hsv_inputs() {
        assert_eq!(convert(Format::Dec, Format::Hex, json!(255)), Some(json!("#0000FF")));
        assert_eq!(convert(Format::Dec, Format::Hex, json!("16777215")), Some(json!("#FFFFFF")));
        assert_eq!(convert(Format::Dec, Format::Hex, json!(16777216)), None);
        assert_eq!(convert(Format::Dec, Format::Hex, json!(1.5)), None);
        assert_eq!(convert(Format::Rgb, Format::Hex, json!("rgb(255, 0, 128)")), Some(json!("#FF0080")));
        assert_eq!(convert(Format::Rgb, Format::Hex, json!([1, 2, 3])), Some(json!("#010203")));
        assert_eq!(convert(Format::Rgb, Format::Hex, json!({"r": 0, "g": 0, "b": 255})), Some(json!("#0000FF")));
        assert_eq!(convert(Format::Rgb, Format::Hex, json!("256 0 0")), None);
        assert_eq!(convert(Format::Rgb, Format::Hex, json!("1 2")), None);
        assert_eq!(convert(Format::Hsv, Format::Hex, json!("120; 100; 100")), Some(json!("#00FF00")));
        assert_eq!(convert(Format::Hsv, Format::Hex, json!("hsv(360, 100, 50)")), Some(json!("#800000")));
        assert_eq!(convert(Format::Hsv, Format::Hex, json!("361 0 0")), None);
    }

    #[test]
    fn hsv_output_is_rounded_to_two_decimals() {
        assert_eq!(render(Format::Hsv, Rgb { r: 0, g: 0, b: 0 }), json!("0, 0, 0"));
        assert_eq!(render(Format::Hsv, Rgb { r: 255, g: 0, b: 0 }), json!("0, 100, 100"));
        assert_eq!(render(Format::Hsv, Rgb { r: 0, g: 0, b: 255 }), json!("240, 100, 100"));
        assert_eq!(render(Format::Hsv, Rgb { r: 255, g: 0, b: 128 }), json!("329.88, 100, 100"));
    }

    #[tokio::test]
    async fn task_stores_the_result() {
        let variables = Variables::default();
        variables.set("c", json!("#00FF00"));
        ColorConverterMacroTask.handle("hex", json!({"to": "rgb", "key": "out", "value": "${c}"}), &variables).await.unwrap();
        assert_eq!(variables.get("out"), Some(json!("0, 255, 0")));
        ColorConverterMacroTask.handle("x", json!({"to": "rgb", "key": "bad", "value": "1"}), &variables).await.unwrap();
        assert_eq!(variables.get("bad"), None);
    }
}
