//! The value syntax of the conf files (js-conf-parser `parseValue`): numbers, booleans and
//! `{...}` objects are typed, everything else is text without single quotes.
use crate::macros::js;
use serde_json::Value;

pub fn parse(raw: &str) -> Value {
    let raw = raw.trim();
    if raw.is_empty() { return Value::Null; }
    let number = js::to_number(&Value::String(raw.to_owned()));
    if !number.is_nan() { return js::number(number); }
    match raw { "true" => return Value::Bool(true), "false" => return Value::Bool(false), _ => {} }
    if raw.starts_with('{') && raw.contains('}') { if let Ok(value) = serde_json::from_str(raw) { return value; } }
    Value::String(raw.replace('\'', ""))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn values_are_typed_like_the_conf_parser() {
        assert_eq!((parse("0.8"), parse("true"), parse("'x'"), parse("")), (json!(0.8), json!(true), json!("x"), Value::Null));
        assert_eq!(parse("{\"a\": 1}"), json!({"a": 1}));
        assert_eq!(parse("plain text"), json!("plain text"));
    }
}
