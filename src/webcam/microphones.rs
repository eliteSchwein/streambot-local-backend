//! The microphones of the webcam integration (`integrations.json` -> `webcam.microphones`). A camera names the ones it
//! sends, any number of them, and one microphone can belong to several cameras.
use super::{devices::AudioSource, runtime_state, stream, Camera};
use crate::{config::integrations, internal::log, macros::js};
use serde::Serialize;
use serde_json::{json, Map, Value};

/// In percent; above 100 amplifies.
const MAX_VOLUME: i64 = 200;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Microphone {
    pub id: String,
    pub name: String,
    /// PulseAudio source name.
    pub source: String,
    pub volume: i64,
    pub muted: bool,
    pub noise_reduction: bool,
}

impl Microphone {
    pub fn new(id: String, name: String, source: String) -> Self { Self { id, name, source, volume: 100, muted: false, noise_reduction: false } }

    fn from_stored(stored: &Value) -> Self {
        let text = |key: &str| stored.get(key).filter(|value| !value.is_null()).map(js::to_string).unwrap_or_default();
        normalize(stored, &Self::new(text("id"), text("name"), text("source")))
    }

    /// The factor for the samples.
    pub fn gain(&self) -> f64 { if self.muted { 0.0 } else { self.volume as f64 / 100.0 } }
}

/// Only the given fields change, each one validated.
fn normalize(input: &Value, current: &Microphone) -> Microphone {
    let mut next = current.clone();
    let text = |key: &str| input.get(key).filter(|value| !value.is_null()).map(js::to_string);
    if let Some(name) = text("name").map(|name| name.trim().chars().take(64).collect::<String>()).filter(|name| !name.is_empty()) { next.name = name; }
    if let Some(source) = text("source") { next.source = source; }
    if let Some(value) = input.get("volume") { next.volume = super::clamp_int(value, 0, MAX_VOLUME, current.volume); }
    if let Some(value) = input.get("muted") { next.muted = js::truthy(value); }
    if let Some(value) = input.get("noise_reduction") { next.noise_reduction = js::truthy(value); }
    next
}

/// The microphones `camera` sends: the attached ones that are connected.
pub fn connected<'a>(camera: &Camera, microphones: &'a [Microphone], sources: &[AudioSource]) -> Vec<&'a Microphone> {
    camera.microphones.iter().filter_map(|id| microphones.iter().find(|microphone| &microphone.id == id))
        .filter(|microphone| is_present(microphone, sources)).collect()
}

pub fn is_present(microphone: &Microphone, sources: &[AudioSource]) -> bool { sources.iter().any(|source| source.name == microphone.source) }

// --- settings -------------------------------------------------------------------------------------------------

fn stored(section: &Value) -> Vec<Microphone> { section["microphones"].as_array().map(|list| list.iter().map(Microphone::from_stored).collect()).unwrap_or_default() }

/// Locked read-modify-write of the `webcam` section. Nothing is written when `change` fails.
async fn change<T>(change: impl FnOnce(&mut Map<String, Value>, &mut Vec<Microphone>) -> Result<T, String>) -> Result<T, String> {
    let mut result = Err(String::new());
    integrations::update(|document| {
        let section = document.entry("webcam").or_insert_with(|| json!({}));
        let mut microphones = stored(section);
        let Some(section) = section.as_object_mut() else { result = Err("invalid webcam settings".into()); return false };
        result = change(section, &mut microphones);
        if result.is_ok() { section.insert("microphones".into(), json!(microphones)); }
        result.is_ok()
    }).await.map_err(|error| error.to_string())?;
    result
}

pub async fn all() -> Vec<Microphone> { stored(&integrations::section("webcam").await) }

static LOADING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Takes over the stored microphones and sends changed volumes to the running streams. One at a time: the
/// last caller reads the newest settings, so an older volume never replaces a newer one.
pub async fn reload() {
    let _one = LOADING.lock().await;
    let microphones = all().await;
    runtime_state().microphones = microphones;
    stream::apply_volumes();
}

fn source_label(source: &str) -> Option<String> { runtime_state().audio_sources.iter().find(|entry| entry.name == source).map(|entry| entry.description.clone()) }

/// The microphone for a PulseAudio source, added when there is none.
fn for_source(microphones: &mut Vec<Microphone>, source: &str) -> String {
    if let Some(known) = microphones.iter().find(|microphone| microphone.source == source) { return known.id.clone(); }
    let microphone = Microphone::new(super::new_id(), source_label(source).unwrap_or_else(|| source.to_owned()), source.to_owned());
    microphones.push(microphone);
    microphones[microphones.len() - 1].id.clone()
}

/// Cameras had the source of their only microphone in `audio_source`.
pub async fn migrate() {
    let is_old = |camera: &Value| camera.get("audio_source").is_some();
    if !integrations::section("webcam").await["cameras"].as_array().is_some_and(|cameras| cameras.iter().any(is_old)) { return; }
    let migrated = change(|section, microphones| {
        for camera in section.get_mut("cameras").and_then(Value::as_array_mut).into_iter().flatten().filter_map(Value::as_object_mut) {
            let Some(source) = camera.remove("audio_source") else { continue };
            let source = source.as_str().unwrap_or_default();
            if !source.is_empty() && !camera.contains_key("microphones") { camera.insert("microphones".into(), json!([for_source(microphones, source)])); }
        }
        Ok(())
    }).await;
    match migrated { Ok(()) => log::notice("webcam microphones migrated to their own list"), Err(error) => log::warn(&format!("webcam microphones not migrated: {error}")) }
}

/// The microphones a camera request asks for. `audio_source` (the only microphone) is what clients sent before
/// microphones had their own list.
pub async fn requested(input: &Value) -> Result<Option<Vec<String>>, String> {
    if let Some(ids) = input.get("microphones") {
        let known = all().await;
        let mut wanted: Vec<String> = Vec::new();
        for id in ids.as_array().ok_or("microphones must be a list of ids")?.iter().map(js::to_string) {
            if !known.iter().any(|microphone| microphone.id == id) { return Err("unknown microphone".into()); }
            if !wanted.contains(&id) { wanted.push(id); }
        }
        return Ok(Some(wanted));
    }
    let Some(source) = input.get("audio_source") else { return Ok(None) };
    let source = if source.is_null() { String::new() } else { js::to_string(source) };
    if source.is_empty() { return Ok(Some(Vec::new())); }
    change(|_, microphones| Ok(Some(vec![for_source(microphones, &source)]))).await
}

// --- actions --------------------------------------------------------------------------------------------------

/// Adds `source`, or the first connected microphone that is not in the list yet.
pub async fn add(input: &Value) -> Result<(), String> {
    let sources = runtime_state().audio_sources.clone();
    change(|_, microphones| {
        let given = input.get("source").filter(|source| js::truthy(source)).map(js::to_string);
        let source = given.or_else(|| sources.iter().find(|source| !microphones.iter().any(|microphone| microphone.source == source.name)).map(|source| source.name.clone())).unwrap_or_default();
        let name = sources.iter().find(|entry| entry.name == source).map_or_else(|| format!("Microphone {}", microphones.len() + 1), |entry| entry.description.clone());
        microphones.push(normalize(input, &Microphone::new(super::new_id(), name, source)));
        Ok(())
    }).await
}

fn position(microphones: &[Microphone], id: &str) -> Result<usize, String> { microphones.iter().position(|microphone| microphone.id == id).ok_or_else(|| "unknown microphone".to_owned()) }

pub async fn update(input: &Value) -> Result<(), String> {
    let id = input.get("id").map(js::to_string).unwrap_or_default();
    change(|_, microphones| {
        let index = position(microphones, &id)?;
        microphones[index] = normalize(input, &microphones[index]);
        Ok(())
    }).await
}

/// Also detaches it from its cameras.
pub async fn remove(id: &str) -> Result<(), String> {
    change(|section, microphones| {
        microphones.remove(position(microphones, id)?);
        for camera in section.get_mut("cameras").and_then(Value::as_array_mut).into_iter().flatten() {
            if let Some(attached) = camera.get_mut("microphones").and_then(Value::as_array_mut) { attached.retain(|attached| attached != id); }
        }
        Ok(())
    }).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_are_validated_and_only_changed_when_given() {
        let current = Microphone { volume: 80, ..Microphone::new("a".into(), "Desk".into(), "usb".into()) };
        assert_eq!(normalize(&json!({}), &current), current);
        let changed = normalize(&json!({"name": "  ", "volume": 900, "muted": 1, "noise_reduction": true, "id": "other"}), &current);
        assert_eq!(changed, Microphone { volume: 200, muted: true, noise_reduction: true, ..current.clone() });
        assert_eq!((normalize(&json!({"volume": -5}), &current).volume, normalize(&json!({"volume": "loud"}), &current).volume), (0, 80));
        assert_eq!((current.gain(), changed.gain()), (0.8, 0.0));
    }

    #[test]
    fn a_camera_sends_its_connected_microphones_in_order() {
        let microphones = [Microphone::new("a".into(), "A".into(), "src-a".into()), Microphone::new("b".into(), "B".into(), "src-b".into()), Microphone::new("c".into(), "C".into(), "src-c".into())];
        let source = |name: &str| AudioSource { name: name.into(), description: name.into() };
        let camera = Camera { microphones: vec!["c".into(), "gone".into(), "b".into(), "a".into()], ..Camera::defaults("cam".into(), "Cam".into(), String::new()) };
        let ids: Vec<&str> = connected(&camera, &microphones, &[source("src-a"), source("src-c")]).iter().map(|microphone| microphone.id.as_str()).collect();
        assert_eq!(ids, ["c", "a"]);
    }
}
