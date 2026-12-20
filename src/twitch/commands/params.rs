//! Command parameters: the spec (from a command file or built in), parsing the words of a chat
//! message against it, and the error replies (TS BaseCommand + TwitchCommands.parseConfigParams).
use super::Context;
use crate::{internal::log, locale::translate, twitch::{client, users}};
use serde_json::{json, Map, Value};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind { Number, String, Subcommand, User, All }

#[derive(Debug, Clone, PartialEq)]
pub struct Param {
    pub name: String,
    pub label: Option<String>,
    pub display_name: Option<String>,
    pub kind: Kind,
    /// TS truthiness of `required` (default true when absent).
    pub required: bool,
    /// `required` is exactly `false` (the `all` parameter only rejects empty text unless it is).
    pub required_is_false: bool,
    pub subcommands: Vec<String>,
}

impl Param {
    /// A built-in parameter (required unless said otherwise).
    pub fn new(name: &str, kind: Kind) -> Self {
        Self { name: name.to_owned(), label: None, display_name: None, kind, required: true, required_is_false: false, subcommands: Vec::new() }
    }
    pub fn optional(mut self) -> Self { self.required = false; self.required_is_false = true; self }
    pub fn labeled(mut self, label: &str) -> Self { self.label = Some(label.to_owned()); self }
}

pub fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Value::String(text) => !text.is_empty(),
        _ => true,
    }
}

/// Reads `params:` of a command file (TS `normalizeArray(currentOption.params ?? [])`).
pub fn from_config(params: &Value) -> Vec<Param> {
    params.as_array().into_iter().flatten().filter_map(Value::as_object).map(|entry| {
        let text = |key: &str| entry.get(key).and_then(Value::as_str).map(str::to_owned);
        let required = entry.get("required");
        Param {
            name: text("name").unwrap_or_default(),
            label: text("label"),
            display_name: text("displayName"),
            kind: match entry.get("type").and_then(Value::as_str) {
                Some("number") => Kind::Number, Some("subcommand") => Kind::Subcommand, Some("user") => Kind::User, Some("all") => Kind::All,
                _ => Kind::String,
            },
            required: required.is_none_or(js_truthy),
            required_is_false: required == Some(&Value::Bool(false)),
            subcommands: entry.get("subcommands").and_then(Value::as_array).into_iter().flatten()
                .filter_map(|sub| sub.get("name").and_then(Value::as_str).map(str::to_owned)).collect(),
        }
    }).collect()
}

#[derive(Debug, Clone, PartialEq)]
pub enum ParamError {
    /// Fewer words than required parameters; the index is the first missing one.
    Missing(usize),
    /// Wrong type, or empty text for the `all` parameter.
    Syntax(usize),
    InvalidSubcommand(usize),
}

/// What a `user` parameter becomes: the full macro user object for file commands, a light
/// Twurple style user (`id`, `name`, `displayName`) for built-in commands.
#[derive(Clone, Copy, PartialEq)]
pub enum UserParam { Full, Light }

/// JS `Number(text)`, `None` for NaN.
pub fn js_number(text: &str) -> Option<f64> {
    let trimmed = text.trim();
    if trimmed.is_empty() { return Some(0.0); }
    match trimmed {
        "Infinity" | "+Infinity" => return Some(f64::INFINITY),
        "-Infinity" => return Some(f64::NEG_INFINITY),
        _ => {}
    }
    for (prefix, radix) in [("0x", 16), ("0X", 16), ("0o", 8), ("0O", 8), ("0b", 2), ("0B", 2)] {
        if let Some(digits) = trimmed.strip_prefix(prefix) { return u64::from_str_radix(digits, radix).ok().map(|n| n as f64); }
    }
    // Rust also accepts "inf", "nan" and "infinity", which JS does not.
    if trimmed.chars().any(|c| c.is_ascii_alphabetic() && !matches!(c, 'e' | 'E')) { return None; }
    trimmed.parse::<f64>().ok()
}

pub fn number_value(number: f64) -> Value {
    if number.fract() == 0.0 && number.abs() < 9.0e15 { json!(number as i64) } else { json!(number) }
}

/// Parses the words of a message into named parameters. `all_may_be_empty` is the file command
/// behaviour for an optional `all` parameter; built-in commands always reject empty text.
pub async fn parse(raw: &[String], spec: &[Param], user_param: UserParam, all_may_be_empty: bool) -> Result<Map<String, Value>, ParamError> {
    let required = spec.iter().filter(|param| param.required).count();
    if raw.len() < required { return Err(ParamError::Missing(raw.len())); }

    let mut params = Map::new();
    if let Some(first) = spec.first().filter(|param| param.kind == Kind::All) {
        let data = raw.join(" ");
        let rejects_empty = if all_may_be_empty { !first.required_is_false } else { true };
        if rejects_empty && data.trim().is_empty() { return Err(ParamError::Syntax(0)); }
        params.insert(first.name.clone(), Value::String(data));
        return Ok(params);
    }

    let mut index = 0;
    for word in raw {
        let Some(param) = spec.get(index) else { continue };
        match param.kind {
            Kind::Number => match js_number(word) {
                Some(number) => { params.insert(param.name.clone(), number_value(number)); }
                None => return Err(ParamError::Syntax(index)),
            },
            Kind::User => {
                let name = word.strip_prefix('@').unwrap_or(word);
                let user = match client() {
                    Some(client) => client.user_by_login(name).await.map_err(|error| log::warn(&format!("user lookup for {name} failed: {error:#}"))).ok().flatten(),
                    None => None,
                };
                let Some(user) = user else { return Err(ParamError::Syntax(index)) };
                let value = match (user_param, client()) {
                    (UserParam::Full, Some(client)) => users::build_user_object(&client, &user).await,
                    _ => json!({"id": user["id"], "name": user["login"], "displayName": user["display_name"]}),
                };
                params.insert(param.name.clone(), value);
            }
            Kind::Subcommand => {
                if !param.subcommands.contains(word) { return Err(ParamError::InvalidSubcommand(index)); }
                params.insert(param.name.clone(), Value::String(word.clone()));
            }
            Kind::String | Kind::All => { params.insert(param.name.clone(), Value::String(word.clone())); }
        }
        index += 1;
    }
    Ok(params)
}

fn display_name(spec: &[Param], index: usize) -> String {
    match spec.get(index) {
        Some(param) => param.label.clone().or_else(|| param.display_name.clone()).filter(|name| !name.is_empty())
            .or_else(|| Some(param.name.clone()).filter(|name| !name.is_empty())).unwrap_or_else(|| format!("param{}", index + 1)),
        None => format!("param{}", index + 1),
    }
}

fn requirement(spec: &[Param], index: usize) -> String {
    match spec.get(index).map(|param| param.kind) {
        Some(Kind::User) => translate("commands.param_requirement_user", &[]),
        Some(Kind::Number) => translate("commands.param_requirement_number", &[]),
        Some(Kind::Subcommand) => translate("commands.param_requirement_subcommand", &[("subcommands", spec[index].subcommands.join(", "))]),
        _ => translate("commands.param_requirement_text", &[]),
    }
}

/// Logs and answers a parameter error (TS `reply*ParamError`): always shown, unlike permission errors.
pub async fn reply_error(context: &Context, command: &str, raw: &[String], spec: &[Param], error: &ParamError) {
    let (kind, index, key) = match error {
        ParamError::Missing(index) => ("missing", *index, "commands.missing_param_detail"),
        ParamError::Syntax(index) | ParamError::InvalidSubcommand(index) => ("invalid", *index, "commands.invalid_param_detail"),
    };
    log::warn(&format!("{kind} param at {index} by {} in {}: {command} {}", context.user_name, context.broadcaster_name, raw.join(" ")));
    let variables = [("command", command.to_owned()), ("name", display_name(spec, index)), ("requirement", requirement(spec, index))];
    context.reply(&translate(key, &variables)).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> { text.split(' ').filter(|w| !w.is_empty()).map(str::to_owned).collect() }

    #[test]
    fn spec_from_config_defaults_to_required() {
        let spec = from_config(&json!([{"name": "target", "type": "string", "required": true, "subcommands": "undefined"},
            {"name": "n", "type": "number", "required": null}, {"name": "x", "type": "user", "required": false}, {"name": "m", "type": "weird"}]));
        assert_eq!(spec.iter().map(|p| (p.required, p.required_is_false)).collect::<Vec<_>>(), [(true, false), (false, false), (false, true), (true, false)]);
        assert_eq!(spec[3].kind, Kind::String, "unknown types are plain words");
        assert!(from_config(&json!("nope")).is_empty());
    }

    #[test]
    fn js_numbers() {
        for (text, expected) in [("5", Some(5.0)), (" 2.5 ", Some(2.5)), ("", Some(0.0)), ("0x10", Some(16.0)), ("1e3", Some(1000.0)), ("-3", Some(-3.0)),
            ("abc", None), ("nan", None), ("inf", None), ("Infinity", Some(f64::INFINITY)), ("1,5", None)] {
            assert_eq!(js_number(text), expected, "{text:?}");
        }
    }

    #[tokio::test]
    async fn parses_words_against_the_spec() {
        let spec = vec![Param::new("amount", Kind::Number), Param::new("mode", Kind::Subcommand), Param::new("note", Kind::String).optional()];
        let mut spec = spec;
        spec[1].subcommands = vec!["add".into(), "remove".into()];
        let ok = parse(&words("5 add hello extra"), &spec, UserParam::Light, true).await.unwrap();
        assert_eq!((&ok["amount"], &ok["mode"], &ok["note"]), (&json!(5), &json!("add"), &json!("hello")), "extra words are ignored");
        assert_eq!(parse(&words("5"), &spec, UserParam::Light, true).await, Err(ParamError::Missing(1)));
        assert_eq!(parse(&words("x add"), &spec, UserParam::Light, true).await, Err(ParamError::Syntax(0)));
        assert_eq!(parse(&words("5 nope"), &spec, UserParam::Light, true).await, Err(ParamError::InvalidSubcommand(1)));
        assert_eq!(parse(&words("5 add"), &spec, UserParam::Light, true).await.unwrap().get("note"), None);
    }

    #[tokio::test]
    async fn all_parameter_takes_the_rest_of_the_line() {
        let required = vec![Param::new("text", Kind::All)];
        let all = parse(&words("hello big world"), &required, UserParam::Light, true).await.unwrap();
        assert_eq!(all["text"], "hello big world");
        assert_eq!(parse(&[], &required, UserParam::Light, true).await, Err(ParamError::Missing(0)));
        let optional = vec![Param::new("text", Kind::All).optional()];
        assert_eq!(parse(&[], &optional, UserParam::Light, true).await.unwrap()["text"], "", "file commands accept an empty optional text");
        assert_eq!(parse(&[], &optional, UserParam::Light, false).await, Err(ParamError::Syntax(0)), "built-ins do not");
    }

    #[test]
    fn display_names_and_requirements() {
        let spec = vec![Param::new("n", Kind::Number).labeled("amount"), Param::new("", Kind::String)];
        assert_eq!(display_name(&spec, 0), "amount");
        assert_eq!(display_name(&spec, 1), "param2");
        assert_eq!(display_name(&spec, 5), "param6");
        assert_eq!(requirement(&spec, 0), translate("commands.param_requirement_number", &[]));
        assert_eq!(requirement(&spec, 9), translate("commands.param_requirement_text", &[]));
    }
}
