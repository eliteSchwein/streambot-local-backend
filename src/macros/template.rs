//! `${path.to.value}` interpolation used by macro tasks.
use regex::{Captures, Regex};
use serde_json::{Map, Value};
use std::sync::LazyLock;

static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\{([^}]+)\}").unwrap());
static EXACT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\$\{([^}]+)\}$").unwrap());

/// `a.b.0.c` lookup. Mirrors JS `acc?.[key]`, including `length` on arrays and strings.
pub fn get_nested<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(root, |current, key| match current {
        Value::Object(map) => map.get(key),
        Value::Array(list) => key.parse::<usize>().ok().and_then(|index| list.get(index)),
        _ => None,
    })
}

/// Same as [`get_nested`] but also resolves `.length`, returning an owned value.
pub fn lookup(root: &Value, path: &str) -> Option<Value> {
    if let Some(value) = get_nested(root, path) {
        return Some(value.clone());
    }
    let (parent, last) = path.rsplit_once('.')?;
    if last != "length" { return None; }
    match get_nested(root, parent)? {
        Value::Array(list) => Some(Value::from(list.len())),
        Value::String(text) => Some(Value::from(text.encode_utf16().count())),
        _ => None,
    }
}

/// JS `String(value)` for JSON values (objects become JSON, like the TS code did).
pub fn to_js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::String(text) => text.clone(),
        Value::Number(number) => format_number(number.as_f64().unwrap_or(0.0)),
        Value::Bool(flag) => flag.to_string(),
        Value::Array(_) | Value::Object(_) => value.to_string(),
    }
}

/// Formats like JS: integral floats have no fractional part.
pub fn format_number(number: f64) -> String {
    if number.is_nan() { return "NaN".into(); }
    if number.is_infinite() { return if number > 0.0 { "Infinity".into() } else { "-Infinity".into() }; }
    if number.fract() == 0.0 && number.abs() < 1e21 { format!("{}", number as i64) } else { number.to_string() }
}

fn replace_all(input: &str, variables: &Value) -> String {
    PLACEHOLDER.replace_all(input, |captures: &Captures| {
        match lookup(variables, captures[1].trim()) {
            None | Some(Value::Null) => String::new(),
            Some(value) => to_js_string(&value),
        }
    }).into_owned()
}

/// Recursively interpolates every string in `input` (TS `interpolateTemplateValue`).
/// A string that is exactly one placeholder keeps the variable's type.
pub fn interpolate_value(input: &Value, variables: &Value) -> Value {
    match input {
        Value::Array(list) => Value::Array(list.iter().map(|item| interpolate_value(item, variables)).collect()),
        Value::Object(map) => Value::Object(map.iter()
            .map(|(key, value)| (key.clone(), interpolate_value(value, variables)))
            .collect::<Map<_, _>>()),
        Value::String(text) => {
            if let Some(captures) = EXACT.captures(text) {
                return match lookup(variables, captures[1].trim()) {
                    None | Some(Value::Null) => Value::String(String::new()),
                    Some(value) => value,
                };
            }
            if !text.contains("${") { return input.clone(); }
            Value::String(replace_all(text, variables))
        }
        other => other.clone(),
    }
}

/// String-only interpolation (TS `fillTemplate` as used inside tasks).
/// Unknown placeholders are kept verbatim, matching `fillTemplate`.
pub fn fill(template: &str, variables: &Value) -> String {
    PLACEHOLDER.replace_all(template, |captures: &Captures| {
        match lookup(variables, captures[1].trim()) {
            None | Some(Value::Null) => captures[0].to_owned(),
            Some(value) => to_js_string(&value),
        }
    }).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn exact_placeholder_keeps_type() {
        let vars = json!({"n": 5, "o": {"a": [1, 2]}});
        assert_eq!(interpolate_value(&json!("${n}"), &vars), json!(5));
        assert_eq!(interpolate_value(&json!("${o.a.1}"), &vars), json!(2));
        assert_eq!(interpolate_value(&json!("${missing}"), &vars), json!(""));
    }

    #[test]
    fn mixed_placeholder_becomes_string() {
        let vars = json!({"n": 5, "o": {"a": 1}, "s": "x"});
        assert_eq!(interpolate_value(&json!("v=${n} ${o} ${s}${none}"), &vars), json!("v=5 {\"a\":1} x"));
    }

    #[test]
    fn nested_structures() {
        let vars = json!({"x": true});
        assert_eq!(interpolate_value(&json!({"a": ["${x}", 1]}), &vars), json!({"a": [true, 1]}));
    }

    #[test]
    fn length_lookup() {
        let vars = json!({"list": [1, 2, 3], "text": "abcd"});
        assert_eq!(lookup(&vars, "list.length"), Some(json!(3)));
        assert_eq!(lookup(&vars, "text.length"), Some(json!(4)));
    }

    #[test]
    fn fill_keeps_unknown() {
        assert_eq!(fill("hi ${a} ${b}", &json!({"a": 1})), "hi 1 ${b}");
    }

    #[test]
    fn number_format() {
        assert_eq!(format_number(3.0), "3");
        assert_eq!(format_number(2.5), "2.5");
    }
}
