//! Chat feedback translations (TS helper/LocaleHelper.ts, locales/de.json + en.json).
//!
//! All translations here are chat feedback, so they follow the *command* language.
use serde_json::Value;
use std::{collections::HashMap, sync::OnceLock};

static LOCALES: OnceLock<HashMap<&'static str, Value>> = OnceLock::new();

fn locales() -> &'static HashMap<&'static str, Value> {
    LOCALES.get_or_init(|| HashMap::from([
        ("de", serde_json::from_str(include_str!("de.json")).expect("locale/de.json is valid JSON")),
        ("en", serde_json::from_str(include_str!("en.json")).expect("locale/en.json is valid JSON")),
    ]))
}

fn lookup<'a>(locale: &'a Value, key: &str) -> Option<&'a str> {
    key.split('.').try_fold(locale, |current, part| current.get(part))?.as_str()
}

/// `{name}` placeholders replaced from `variables`; unknown ones stay as they are.
fn fill(text: &str, variables: &[(&str, String)]) -> String {
    let mut result = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('{') {
        result.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('}') {
            Some(end) if !after[..end].contains('{') => {
                let name = &after[..end];
                match variables.iter().find(|(key, _)| *key == name) {
                    Some((_, value)) => result.push_str(value),
                    None => { result.push('{'); result.push_str(name); result.push('}'); }
                }
                rest = &after[end + 1..];
            }
            _ => { result.push('{'); rest = after; }
        }
    }
    result.push_str(rest);
    result
}

/// TS `translate(key, variables)` in the given language: that language, then English, then German,
/// then the key itself.
pub fn translate_in(language: &str, key: &str, variables: &[(&str, String)]) -> String {
    let locales = locales();
    let text = locales.get(language).or_else(|| locales.get("en")).and_then(|locale| lookup(locale, key))
        .or_else(|| lookup(&locales["en"], key))
        .or_else(|| lookup(&locales["de"], key))
        .unwrap_or(key);
    fill(text, variables)
}

/// TS `translate`, in the configured command language.
pub fn translate(key: &str, variables: &[(&str, String)]) -> String {
    translate_in(&crate::config::settings::command_language(), key, variables)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn falls_back_through_languages_to_the_key() {
        let german = translate_in("de", "commands.permission_denied", &[]);
        let english = translate_in("en", "commands.permission_denied", &[]);
        assert_ne!(german, english);
        assert_eq!(translate_in("xx", "commands.permission_denied", &[]), english, "unknown language uses English");
        assert_eq!(translate_in("en", "no.such.key", &[]), "no.such.key");
        assert_eq!(translate_in("en", "commands", &[]), "commands", "a section is not a string");
    }

    #[test]
    fn placeholders_are_filled_and_unknown_ones_kept() {
        assert_eq!(fill("hi {name}, {x} {unclosed", &[("name", "Bob".into())]), "hi Bob, {x} {unclosed");
        assert_eq!(fill("{a}{a}", &[("a", "1".into())]), "11");
        let overview = translate_in("en", "commands.overview", &[("commands", "a, b".into())]);
        assert!(overview.contains("a, b") && !overview.contains("{commands}"));
    }
}
