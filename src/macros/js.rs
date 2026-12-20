//! JavaScript value semantics for the macro tasks that evaluate expressions
//! (TS did this with native operators on `any`).
use serde_json::{Number, Value};

/// A JSON number the way `JSON.stringify` writes it: integral values without a fraction,
/// `NaN`/`Infinity` as `null`.
pub fn number(value: f64) -> Value {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        Value::from(value as i64)
    } else {
        Number::from_f64(value).map(Value::Number).unwrap_or(Value::Null)
    }
}

pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// JS `String(value)`: arrays join their elements with `,`, objects are `[object Object]`.
pub fn to_string(value: &Value) -> String {
    match value {
        Value::Array(list) => list.iter().map(|item| if item.is_null() { String::new() } else { to_string(item) }).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
        other => crate::macros::template::to_js_string(other),
    }
}

/// JS `Number(text)`.
fn string_to_number(text: &str) -> f64 {
    let text = text.trim();
    if text.is_empty() { return 0.0; }
    for (prefix, radix) in [("0x", 16), ("0X", 16), ("0o", 8), ("0O", 8), ("0b", 2), ("0B", 2)] {
        if let Some(digits) = text.strip_prefix(prefix) {
            return u64::from_str_radix(digits, radix).map(|n| n as f64).unwrap_or(f64::NAN);
        }
    }
    match text {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    // Rust also accepts "inf", "nan" and "infinity"; JS does not.
    if text.chars().any(|c| !(c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-'))) { return f64::NAN; }
    text.parse().unwrap_or(f64::NAN)
}

/// JS `Number(value)`.
pub fn to_number(value: &Value) -> f64 {
    match value {
        Value::Null => 0.0,
        Value::Bool(flag) => f64::from(u8::from(*flag)),
        Value::Number(number) => number.as_f64().unwrap_or(f64::NAN),
        Value::String(text) => string_to_number(text),
        Value::Array(_) | Value::Object(_) => string_to_number(&to_string(value)),
    }
}

/// `ToPrimitive`: arrays and objects become their string form.
fn primitive(value: &Value) -> Value {
    match value {
        Value::Array(_) | Value::Object(_) => Value::String(to_string(value)),
        other => other.clone(),
    }
}

/// JS `a + b`.
pub fn add(left: &Value, right: &Value) -> Value {
    let (left, right) = (primitive(left), primitive(right));
    if left.is_string() || right.is_string() {
        return Value::String(to_string(&left) + &to_string(&right));
    }
    number(to_number(&left) + to_number(&right))
}

/// JS `a < b` style comparison: `None` when either side is NaN. Two strings compare as text.
pub fn compare(left: &Value, right: &Value) -> Option<std::cmp::Ordering> {
    let (left, right) = (primitive(left), primitive(right));
    if let (Value::String(a), Value::String(b)) = (&left, &right) {
        return Some(a.encode_utf16().cmp(b.encode_utf16()));
    }
    to_number(&left).partial_cmp(&to_number(&right))
}

/// JS `===`. Arrays and objects compare by content (the TS code compared references of
/// values that were parsed from the same variables).
pub fn strict_equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        _ => left == right,
    }
}

/// JS `==`.
pub fn loose_equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Null, Value::Null) => true,
        (Value::Null, _) | (_, Value::Null) => false,
        (Value::Array(_) | Value::Object(_), Value::Array(_) | Value::Object(_)) => left == right,
        (Value::String(_), Value::String(_)) => left == right,
        (Value::Array(_) | Value::Object(_), other) | (other, Value::Array(_) | Value::Object(_)) => {
            let object = if matches!(left, Value::Array(_) | Value::Object(_)) { left } else { right };
            loose_equal(&primitive(object), other)
        }
        _ => to_number(left) == to_number(right),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numbers_serialize_like_json_stringify() {
        assert_eq!(number(3.0), json!(3));
        assert_eq!(number(0.5), json!(0.5));
        assert_eq!(number(f64::NAN), Value::Null);
    }

    #[test]
    fn number_coercion() {
        assert_eq!(to_number(&json!("  12 ")), 12.0);
        assert_eq!(to_number(&json!("")), 0.0);
        assert_eq!(to_number(&json!("0x10")), 16.0);
        assert!(to_number(&json!("inf")).is_nan());
        assert!(to_number(&json!("12px")).is_nan());
        assert_eq!(to_number(&json!([5])), 5.0);
        assert_eq!(to_number(&Value::Null), 0.0);
    }

    #[test]
    fn plus_concatenates_when_a_side_is_text() {
        assert_eq!(add(&json!("a"), &json!(1)), json!("a1"));
        assert_eq!(add(&json!(1), &json!(2)), json!(3));
        assert_eq!(add(&json!(true), &json!(1)), json!(2));
        assert_eq!(add(&json!([1, 2]), &json!(3)), json!("1,23"));
    }

    #[test]
    fn comparisons() {
        use std::cmp::Ordering::*;
        assert_eq!(compare(&json!("10"), &json!("9")), Some(Less));
        assert_eq!(compare(&json!("10"), &json!(9)), Some(Greater));
        assert_eq!(compare(&json!("x"), &json!(1)), None);
    }

    #[test]
    fn equality() {
        assert!(loose_equal(&json!("1"), &json!(1)));
        assert!(loose_equal(&json!(true), &json!(1)));
        assert!(!loose_equal(&Value::Null, &json!(0)));
        assert!(loose_equal(&Value::Null, &Value::Null));
        assert!(!strict_equal(&json!("1"), &json!(1)));
        assert!(strict_equal(&json!(1), &json!(1.0)));
    }
}
