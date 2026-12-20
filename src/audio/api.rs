//! The audio APIs (TS api/Common/*Audio*, LinkSinkApi, SetVolumeApi) and the `audio` macro channel
//! (TS AudioMacroTask).
use super::*;
use crate::{abstracts::{api::FnApi, macro_task::{MacroTask, TaskFuture, Variables}}, macros, server::apis::register as add};

fn text(data: &Value, key: &str) -> String { data.get(key).filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default() }
fn missing(data: &Value, key: &str) -> bool { !js::truthy(&data[key]) }
fn absent(data: &Value, key: &str) -> bool { data.get(key).is_none_or(Value::is_null) }

fn register_endpoints() -> Result<(), String> {
    add(FnApi::post("audio/presets/apply", "audio_preset_apply", |data| async move { apply_preset(&text(&data, "name")).await }))?;
    add(FnApi::post("audio/presets/delete", "audio_preset_delete", |data| async move { delete_preset(&text(&data, "name")) }))?;
    add(FnApi::post("audio/presets/save", "audio_preset_save", |data| async move {
        let object = |key: &str| if data[key].is_object() { data[key].clone() } else { Value::Null };
        let array = |key: &str| if data[key].is_array() { data[key].clone() } else { json!([]) };
        save_preset(PresetRequest {
            name: text(&data, "name"), include_volumes: data["include_volumes"] != json!(false), include_outputs: data["include_outputs"] == json!(true),
            volume_interfaces: array("volume_interfaces"), output_interfaces: array("output_interfaces"), output_mappings: object("output_mappings"),
            volume_states: object("volume_states"), physical_output_names: array("physical_output_names"), physical_output_states: object("physical_output_states"),
        }).await
    }))?;
    add(FnApi::post("audio/output/mute", "set_audio_output_mute", |data| async move { set_output_mute(&text(&data, "output"), data["muted"] == json!(true)).await }))?;
    add(FnApi::post("set_audio_output_volume", "set_audio_output_volume", |data| async move {
        if missing(&data, "output") { return json!({"error": "missing output"}); }
        if absent(&data, "volume") { return json!({"error": "missing volume"}); }
        set_output_volume(data["output"].as_str().unwrap_or("\u{0}"), js::to_number(&data["volume"])).await
    }))?;
    add(FnApi::post("link_sink", "link_sink", |data| async move {
        if missing(&data, "interface") { return json!({"error": "missing interface"}); }
        let interface = text(&data, "interface");
        let unlink = [json!(true), json!("true")].contains(&data["unlink"]) || [json!(false), json!("false")].contains(&data["linked"]) || data["output"].is_null() && data.get("output").is_some();
        if unlink { return unlink_output(&interface, data["output"].as_str()).await; }
        if missing(&data, "output") { return json!({"error": "missing output"}); }
        link_output(&interface, &text(&data, "output")).await
    }))?;
    add(FnApi::post("set_link_volume", "set_link_volume", |data| async move {
        if missing(&data, "interface") { return json!({"error": "missing interface"}); }
        if missing(&data, "output") { return json!({"error": "missing output"}); }
        if absent(&data, "volume") { return json!({"error": "missing volume"}); }
        set_link_volume(&text(&data, "interface"), &text(&data, "output"), js::to_number(&data["volume"])).await
    }))?;
    add(FnApi::post("set_per_link_control", "set_per_link_control", |data| async move {
        if missing(&data, "interface") { return json!({"error": "missing interface"}); }
        set_per_link_control(&text(&data, "interface"), [json!(true), json!("true")].contains(&data["enabled"])).await
    }))?;
    add(FnApi::post("set_volume", "set_volume", |data| async move {
        if missing(&data, "interface") { return json!({"error": "missing interface"}); }
        if absent(&data, "volume") { return json!({"error": "missing volume"}); }
        set_volume(&text(&data, "interface"), js::to_number(&data["volume"]), true, true).await;
        Value::Null
    }))?;
    Ok(())
}

pub fn register() -> Result<(), String> {
    macros::register_task(AudioMacroTask);
    register_endpoints()
}

/// The first of `keys` that is set (JS `a ?? b ?? c`), as text.
fn first_text(data: &Value, keys: &[&str]) -> String {
    keys.iter().find_map(|key| data.get(*key).filter(|v| !v.is_null())).map(|v| js::to_string(v).trim().to_owned()).unwrap_or_default()
}

fn percent(data: &Value, keys: &[&str]) -> f64 {
    keys.iter().find_map(|key| data.get(*key).filter(|v| !v.is_null())).map_or(f64::NAN, js::to_number)
}

pub struct AudioMacroTask;
impl MacroTask for AudioMacroTask {
    fn channel(&self) -> &'static str { "audio" }
    fn handle<'a>(&'a self, method: &'a str, data: Value, _variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            if method == "load_preset" {
                let name = first_text(&data, &["name", "preset", "preset_name"]);
                if name.is_empty() { log::warn("audio load_preset requires preset name"); return Ok(()); }
                let result = apply_preset(&name).await;
                match result.get("error").filter(|error| js::truthy(error)) {
                    Some(error) => log::warn(&format!("loading audio preset {name} failed: {}", js::to_string(error))),
                    None => log::regular(&format!("audio preset loaded: {name}")),
                }
                return Ok(());
            }
            if !["set_volume", "adjust_volume", "relative_volume", "set_link_volume"].contains(&method) {
                log::warn(&format!("invalid audio method: {method}"));
                return Ok(());
            }

            let interface = first_text(&data, &["interface", "audio_interface", "audioInterface"]);
            if interface.is_empty() { log::warn(&format!("audio {method} requires interface")); return Ok(()); }
            let Some(current) = audio().data.get(&interface).cloned() else { log::warn(&format!("unknown audio interface: {interface}")); return Ok(()) };
            let rounded = |volume: f64| (volume * 100.0).round();

            match method {
                "set_link_volume" => {
                    let output = first_text(&data, &["output", "audio_output", "link"]);
                    let value = percent(&data, &["volume", "value"]);
                    if output.is_empty() { log::warn("audio set_link_volume requires output"); return Ok(()); }
                    if !value.is_finite() { log::warn("audio set_link_volume requires numeric volume"); return Ok(()); }
                    let normalized = value.clamp(0.0, 100.0) / 100.0;
                    let result = set_link_volume(&interface, &output, normalized).await;
                    match result.get("error").filter(|error| js::truthy(error)) {
                        Some(error) => log::warn(&format!("audio {interface} -> {output} link volume failed: {}", js::to_string(error))),
                        None => log::regular(&format!("audio {interface} -> {output} link volume set to {}%", rounded(normalized))),
                    }
                }
                "set_volume" => {
                    let value = percent(&data, &["volume", "value"]);
                    if !value.is_finite() { log::warn("audio set_volume requires numeric volume"); return Ok(()); }
                    let normalized = value.clamp(0.0, 100.0) / 100.0;
                    set_volume(&interface, normalized, true, true).await;
                    log::regular(&format!("audio {interface} volume set to {}%", rounded(normalized)));
                }
                _ => {
                    let delta = percent(&data, &["volume", "value", "delta"]);
                    if !delta.is_finite() { log::warn("audio adjust_volume requires numeric adjustment"); return Ok(()); }
                    let now = number_of(&[current.get("current_volume"), current.get("default_volume")], 0.0);
                    let next = (now + delta / 100.0).clamp(0.0, 1.0);
                    set_volume(&interface, next, true, true).await;
                    log::regular(&format!("audio {interface} volume adjusted by {delta}% to {}%", rounded(next)));
                }
            }
            Ok(())
        })
    }
}
