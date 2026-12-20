//! The tested models per RAM size (`meta/ollama.json`) and the context sizes (TS OllamaHelper).
use crate::{macros::js, update};
use serde::Serialize;
use serde_json::Value;

pub const MIN_CONTEXT_SIZE: u64 = 512;
pub const MAX_CONTEXT_SIZE: u64 = 131_072;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Recommendation { pub context_size: u64 }

#[derive(Debug, Clone, PartialEq)]
pub struct Tier {
    /// Minimum total RAM in MiB.
    pub ram: u64,
    pub recommended_model: String,
    pub models: Vec<(String, Recommendation)>,
}

/// `Number(value ?? 0)`, finite and positive, floored; anything else is 0 (automatic).
pub fn normalize_context_size(value: &Value) -> u64 {
    let size = if value.is_null() { 0.0 } else { js::to_number(value) };
    if size.is_finite() && size > 0.0 { size.floor() as u64 } else { 0 }
}

/// Total RAM in MiB (`os.totalmem()`).
pub fn ram_mib() -> u64 {
    std::fs::read_to_string("/proc/meminfo").ok()
        .and_then(|meminfo| meminfo.lines().find_map(|line| line.strip_prefix("MemTotal:").and_then(|rest| rest.trim().trim_end_matches("kB").trim().parse::<u64>().ok())))
        .map_or(0, |kib| kib / 1024)
}

/// `"4000": {"recommended_model": "gemma3:1b", "models": {"gemma3:1b": {"context_size": 4096}}}`; the old format
/// (`"4000": ["gemma3:1b"]`) is still accepted.
pub fn parse_tiers(parsed: &Value) -> Vec<Tier> {
    let Some(map) = parsed.as_object() else { return Vec::new() };
    let mut tiers = Vec::new();
    for (ram_key, entry) in map {
        let Some(ram) = ram_key.trim().parse::<f64>().ok().filter(|ram| ram.is_finite()) else { continue };
        let mut models = Vec::new();
        let mut recommended_model = String::new();
        if let Some(list) = entry.as_array() {
            for model in list {
                let name = js::to_string(model).trim().to_owned();
                if !name.is_empty() { models.push((name, Recommendation { context_size: 0 })); }
            }
        } else if let Some(object) = entry.as_object() {
            for (model, config) in object.get("models").and_then(Value::as_object).into_iter().flatten() {
                let name = model.trim().to_owned();
                if !name.is_empty() { models.push((name, Recommendation { context_size: normalize_context_size(config.get("context_size").unwrap_or(&Value::Null)) })); }
            }
            recommended_model = object.get("recommended_model").filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default().trim().to_owned();
        } else { continue; }
        tiers.push(Tier { ram: ram as u64, recommended_model, models });
    }
    tiers.sort_by_key(|tier| tier.ram);
    tiers
}

pub fn read_tiers() -> Result<Vec<Tier>, String> {
    let path = update::bundled("meta", "ollama.json").map_err(|_| "ollama.json not found".to_owned())?;
    let content = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
    let parsed: Value = serde_json::from_str(&content).map_err(|error| error.to_string())?;
    Ok(parse_tiers(&parsed))
}

/// Recommendations of every tier up to this device's RAM; higher tiers override the context size of lower ones.
/// In the order the models first appear (like the JS object of TS).
pub fn recommendations(tiers: &[Tier], ram_mib: u64) -> Vec<(String, Recommendation)> {
    let mut found: Vec<(String, Recommendation)> = Vec::new();
    for tier in tiers.iter().filter(|tier| tier.ram <= ram_mib) {
        for (model, recommendation) in &tier.models {
            match found.iter_mut().find(|(known, _)| known == model) {
                Some((_, known)) => if recommendation.context_size > 0 { known.context_size = recommendation.context_size; },
                None => found.push((model.clone(), recommendation.clone())),
            }
        }
    }
    found
}

pub fn context_size_of(found: &[(String, Recommendation)], model: &str) -> u64 { found.iter().find(|(known, _)| known == model).map_or(0, |(_, recommendation)| recommendation.context_size) }

/// The recommended model of the highest tier that fits and lists it.
pub fn recommended_model(tiers: &[Tier], ram_mib: u64) -> String {
    tiers.iter().filter(|tier| tier.ram <= ram_mib).rev().find(|tier| !tier.recommended_model.is_empty() && tier.models.iter().any(|(model, _)| *model == tier.recommended_model)).map(|tier| tier.recommended_model.clone()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tiers_are_read_in_both_formats_and_sorted() {
        let tiers = parse_tiers(&json!({"8000": {"recommended_model": "b", "models": {"a": {"context_size": 8192}, "b": {"context_size": "4096"}, " ": {}}}, "x": ["no"], "2000": [" a ", ""], "4000": 5}));
        assert_eq!(tiers.iter().map(|tier| tier.ram).collect::<Vec<_>>(), [2000, 8000]);
        assert_eq!(tiers[0], Tier { ram: 2000, recommended_model: String::new(), models: vec![("a".into(), Recommendation { context_size: 0 })] });
        assert_eq!(tiers[1].models.len(), 2);
        assert_eq!(tiers[1].models[1].1.context_size, 4096);
    }

    #[test]
    fn higher_tiers_override_the_context_size_and_the_recommended_model_must_be_listed() {
        let tiers = parse_tiers(&json!({
            "2000": {"recommended_model": "s", "models": {"s": {"context_size": 4096}}},
            "4000": {"recommended_model": "m", "models": {"s": {"context_size": 8192}, "m": {"context_size": 0}}},
            "8000": {"recommended_model": "ghost", "models": {"m": {"context_size": 2048}}}}));
        let found = recommendations(&tiers, 5000);
        assert_eq!((context_size_of(&found, "s"), context_size_of(&found, "m")), (8192, 0));
        assert_eq!(found.iter().map(|(model, _)| model.as_str()).collect::<Vec<_>>(), ["s", "m"]);
        assert_eq!(recommended_model(&tiers, 5000), "m");
        assert_eq!(context_size_of(&recommendations(&tiers, 9000), "m"), 2048);
        assert_eq!(recommended_model(&tiers, 9000), "m", "the 8000 tier recommends a model it does not list");
        assert_eq!(recommended_model(&tiers, 1000), "");
        assert!(recommendations(&tiers, 1000).is_empty());
    }

    #[test]
    fn context_sizes_are_positive_whole_numbers_or_automatic() {
        for (value, expected) in [(json!(null), 0), (json!(4096.9), 4096), (json!("8192"), 8192), (json!(-5), 0), (json!("x"), 0), (json!(0), 0)] { assert_eq!(normalize_context_size(&value), expected, "{value}"); }
    }

    #[test]
    fn the_shipped_recommendations_parse() {
        let tiers = read_tiers().unwrap();
        assert!(tiers.len() >= 3 && recommended_model(&tiers, 8000) == "qwen3:1.7b");
    }
}
