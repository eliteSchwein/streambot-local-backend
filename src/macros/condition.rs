//! Evaluates macro `condition` checks.
//!
//! The TypeScript backend ran checks through `Function("return (...)")`. Real
//! checks are small JS expressions such as `'${x}' === 'true'` or
//! `${timer.active} === true && ${timer.time} < 10`, so instead of embedding a
//! JS engine this implements that subset with JS semantics: literals, `!`,
//! unary `-`, `+ - * / %`, comparisons, `== != === !==`, `&& ||`, parentheses
//! and array/object literals (from JSON-stringified variables). Anything else,
//! like a bare identifier, is an error and evaluates to `false` — exactly what
//! the `ReferenceError`/`SyntaxError` did in TS.
use super::template::{format_number, lookup};
use regex::{Captures, Regex};
use serde_json::Value;
use std::sync::LazyLock;

static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\{([^}]+)\}").unwrap());

#[derive(Debug, Clone, PartialEq)]
enum Js {
    Undefined,
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    /// Arrays and objects: truthy, and never equal to anything (reference semantics).
    Obj,
}

/// JavaScript's `String(value)`.
impl std::fmt::Display for Js {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Js::Undefined => formatter.write_str("undefined"),
            Js::Null => formatter.write_str("null"),
            Js::Bool(flag) => write!(formatter, "{flag}"),
            Js::Num(number) => formatter.write_str(&format_number(*number)),
            Js::Str(text) => formatter.write_str(text),
            Js::Obj => formatter.write_str("[object Object]"),
        }
    }
}

impl Js {
    fn truthy(&self) -> bool {
        match self {
            Js::Undefined | Js::Null => false,
            Js::Bool(flag) => *flag,
            Js::Num(number) => *number != 0.0 && !number.is_nan(),
            Js::Str(text) => !text.is_empty(),
            Js::Obj => true,
        }
    }

    fn to_number(&self) -> f64 {
        match self {
            Js::Undefined | Js::Obj => f64::NAN,
            Js::Null => 0.0,
            Js::Bool(flag) => if *flag { 1.0 } else { 0.0 },
            Js::Num(number) => *number,
            Js::Str(text) => {
                let text = text.trim();
                if text.is_empty() { return 0.0; }
                if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
                    return i64::from_str_radix(hex, 16).map(|v| v as f64).unwrap_or(f64::NAN);
                }
                match text {
                    "Infinity" | "+Infinity" => f64::INFINITY,
                    "-Infinity" => f64::NEG_INFINITY,
                    _ if text.chars().any(|c| c.is_ascii_alphabetic() && c != 'e' && c != 'E') => f64::NAN,
                    _ => text.parse().unwrap_or(f64::NAN),
                }
            }
        }
    }

    fn strict_eq(&self, other: &Js) -> bool {
        match (self, other) {
            (Js::Num(a), Js::Num(b)) => a == b,
            (Js::Obj, _) | (_, Js::Obj) => false,
            (a, b) => a == b,
        }
    }

    fn loose_eq(&self, other: &Js) -> bool {
        match (self, other) {
            (Js::Undefined | Js::Null, Js::Undefined | Js::Null) => true,
            (Js::Undefined | Js::Null, _) | (_, Js::Undefined | Js::Null) => false,
            (Js::Obj, _) | (_, Js::Obj) => false,
            (Js::Str(a), Js::Str(b)) => a == b,
            (a, b) if std::mem::discriminant(a) == std::mem::discriminant(b) => a.strict_eq(b),
            (a, b) => a.to_number() == b.to_number(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Token { Num(f64), Str(String), Ident(String), Op(&'static str) }

const OPERATORS: &[&str] = &[
    "===", "!==", "==", "!=", "<=", ">=", "&&", "||",
    "<", ">", "!", "+", "-", "*", "/", "%", "(", ")", "[", "]", "{", "}", ",", ":",
];

fn tokenize(input: &str) -> Result<Vec<Token>, String> {
    let chars: Vec<char> = input.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        if c.is_whitespace() { index += 1; continue; }
        if c == '\'' || c == '"' {
            let mut text = String::new();
            index += 1;
            loop {
                let Some(&next) = chars.get(index) else { return Err("unterminated string".into()) };
                index += 1;
                if next == c { break; }
                if next != '\\' { text.push(next); continue; }
                let Some(&escaped) = chars.get(index) else { return Err("bad escape".into()) };
                index += 1;
                match escaped {
                    'n' => text.push('\n'),
                    't' => text.push('\t'),
                    'r' => text.push('\r'),
                    'b' => text.push('\u{8}'),
                    'f' => text.push('\u{c}'),
                    'u' => {
                        let hex: String = chars.get(index..index + 4).ok_or("bad unicode escape")?.iter().collect();
                        let code = u32::from_str_radix(&hex, 16).map_err(|_| "bad unicode escape")?;
                        index += 4;
                        // Surrogate pairs come from JSON.stringify of astral characters.
                        if (0xD800..0xDC00).contains(&code) && chars.get(index) == Some(&'\\') && chars.get(index + 1) == Some(&'u') {
                            let low: String = chars.get(index + 2..index + 6).ok_or("bad unicode escape")?.iter().collect();
                            let low = u32::from_str_radix(&low, 16).map_err(|_| "bad unicode escape")?;
                            index += 6;
                            let combined = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                            text.push(char::from_u32(combined).unwrap_or('\u{FFFD}'));
                        } else {
                            text.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
                        }
                    }
                    other => text.push(other),
                }
            }
            tokens.push(Token::Str(text));
            continue;
        }
        if c.is_ascii_digit() || (c == '.' && chars.get(index + 1).is_some_and(char::is_ascii_digit)) {
            let start = index;
            while index < chars.len() && (chars[index].is_ascii_alphanumeric() || chars[index] == '.'
                || ((chars[index] == '+' || chars[index] == '-') && matches!(chars[index - 1], 'e' | 'E'))) {
                index += 1;
            }
            let literal: String = chars[start..index].iter().collect();
            let number = Js::Str(literal.clone()).to_number();
            if number.is_nan() { return Err(format!("invalid number {literal}")); }
            tokens.push(Token::Num(number));
            continue;
        }
        if c.is_alphabetic() || c == '_' || c == '$' {
            let start = index;
            while index < chars.len() && (chars[index].is_alphanumeric() || chars[index] == '_' || chars[index] == '$') { index += 1; }
            tokens.push(Token::Ident(chars[start..index].iter().collect()));
            continue;
        }
        let rest: String = chars[index..chars.len().min(index + 3)].iter().collect();
        let Some(op) = OPERATORS.iter().find(|op| rest.starts_with(**op)) else {
            return Err(format!("unexpected character {c}"));
        };
        tokens.push(Token::Op(op));
        index += op.chars().count();
    }
    Ok(tokens)
}

struct Parser { tokens: Vec<Token>, position: usize }

impl Parser {
    fn peek_op(&self) -> Option<&'static str> {
        match self.tokens.get(self.position) { Some(Token::Op(op)) => Some(op), _ => None }
    }
    fn eat(&mut self, op: &str) -> bool {
        if self.peek_op() == Some(op) { self.position += 1; true } else { false }
    }
    fn expect(&mut self, op: &str) -> Result<(), String> {
        if self.eat(op) { Ok(()) } else { Err(format!("expected {op}")) }
    }

    fn expression(&mut self) -> Result<Js, String> { self.or() }

    // `&&`/`||` evaluate both sides here; every operand is side-effect free,
    // and errors on the unevaluated side were syntax errors in JS anyway.
    fn or(&mut self) -> Result<Js, String> {
        let mut left = self.and()?;
        while self.eat("||") {
            let right = self.and()?;
            if !left.truthy() { left = right; }
        }
        Ok(left)
    }
    fn and(&mut self) -> Result<Js, String> {
        let mut left = self.equality()?;
        while self.eat("&&") {
            let right = self.equality()?;
            if left.truthy() { left = right; }
        }
        Ok(left)
    }
    fn equality(&mut self) -> Result<Js, String> {
        let mut left = self.relational()?;
        while let Some(op @ ("===" | "!==" | "==" | "!=")) = self.peek_op() {
            self.position += 1;
            let right = self.relational()?;
            left = Js::Bool(match op {
                "===" => left.strict_eq(&right),
                "!==" => !left.strict_eq(&right),
                "==" => left.loose_eq(&right),
                _ => !left.loose_eq(&right),
            });
        }
        Ok(left)
    }
    fn relational(&mut self) -> Result<Js, String> {
        let mut left = self.additive()?;
        while let Some(op @ ("<" | "<=" | ">" | ">=")) = self.peek_op() {
            self.position += 1;
            let right = self.additive()?;
            left = Js::Bool(match (&left, &right) {
                (Js::Str(a), Js::Str(b)) => match op { "<" => a < b, "<=" => a <= b, ">" => a > b, _ => a >= b },
                _ => {
                    let (a, b) = (left.to_number(), right.to_number());
                    match op { "<" => a < b, "<=" => a <= b, ">" => a > b, _ => a >= b }
                }
            });
        }
        Ok(left)
    }
    fn additive(&mut self) -> Result<Js, String> {
        let mut left = self.multiplicative()?;
        while let Some(op @ ("+" | "-")) = self.peek_op() {
            self.position += 1;
            let right = self.multiplicative()?;
            left = if op == "+" && (matches!(left, Js::Str(_) | Js::Obj) || matches!(right, Js::Str(_) | Js::Obj)) {
                Js::Str(left.to_string() + &right.to_string())
            } else if op == "+" {
                Js::Num(left.to_number() + right.to_number())
            } else {
                Js::Num(left.to_number() - right.to_number())
            };
        }
        Ok(left)
    }
    fn multiplicative(&mut self) -> Result<Js, String> {
        let mut left = self.unary()?;
        while let Some(op @ ("*" | "/" | "%")) = self.peek_op() {
            self.position += 1;
            let (a, b) = (left.to_number(), self.unary()?.to_number());
            left = Js::Num(match op { "*" => a * b, "/" => a / b, _ => a % b });
        }
        Ok(left)
    }
    fn unary(&mut self) -> Result<Js, String> {
        if self.eat("!") { return Ok(Js::Bool(!self.unary()?.truthy())); }
        if self.eat("-") { return Ok(Js::Num(-self.unary()?.to_number())); }
        if self.eat("+") { return Ok(Js::Num(self.unary()?.to_number())); }
        self.primary()
    }
    fn primary(&mut self) -> Result<Js, String> {
        let token = self.tokens.get(self.position).cloned().ok_or("unexpected end")?;
        self.position += 1;
        match token {
            Token::Num(number) => Ok(Js::Num(number)),
            Token::Str(text) => Ok(Js::Str(text)),
            Token::Ident(name) => match name.as_str() {
                "true" => Ok(Js::Bool(true)),
                "false" => Ok(Js::Bool(false)),
                "null" => Ok(Js::Null),
                "undefined" => Ok(Js::Undefined),
                "NaN" => Ok(Js::Num(f64::NAN)),
                "Infinity" => Ok(Js::Num(f64::INFINITY)),
                _ => Err(format!("{name} is not defined")),
            },
            Token::Op("(") => {
                let value = self.expression()?;
                self.expect(")")?;
                Ok(value)
            }
            Token::Op("[") => {
                while !self.eat("]") {
                    self.expression()?;
                    if !self.eat(",") { self.expect("]")?; break; }
                }
                Ok(Js::Obj)
            }
            Token::Op("{") => {
                while !self.eat("}") {
                    match self.tokens.get(self.position) {
                        Some(Token::Str(_) | Token::Ident(_) | Token::Num(_)) => self.position += 1,
                        _ => return Err("invalid object key".into()),
                    }
                    self.expect(":")?;
                    self.expression()?;
                    if !self.eat(",") { self.expect("}")?; break; }
                }
                Ok(Js::Obj)
            }
            Token::Op(op) => Err(format!("unexpected {op}")),
        }
    }
}

fn evaluate_expression(expression: &str) -> Result<bool, String> {
    let mut parser = Parser { tokens: tokenize(expression)?, position: 0 };
    if parser.tokens.is_empty() { return Err("empty expression".into()); }
    let value = parser.expression()?;
    if parser.position != parser.tokens.len() { return Err("unexpected trailing tokens".into()); }
    Ok(value.truthy())
}

/// TS `evaluateCondition`: booleans pass through, non-strings are false,
/// remaining `${...}` placeholders are substituted as JS literals.
pub fn evaluate(check: &Value, variables: &Value) -> bool {
    let text = match check {
        Value::Bool(flag) => return *flag,
        Value::String(text) if !text.trim().is_empty() => text,
        _ => return false,
    };
    let expression = PLACEHOLDER.replace_all(text, |captures: &Captures| {
        match lookup(variables, captures[1].trim()) {
            None => "undefined".to_owned(),
            Some(Value::String(value)) if value.trim().eq_ignore_ascii_case("true") => "true".to_owned(),
            Some(Value::String(value)) if value.trim().eq_ignore_ascii_case("false") => "false".to_owned(),
            Some(value) => value.to_string(),
        }
    });
    evaluate_expression(&expression).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn eval(expression: &str) -> bool { evaluate(&json!(expression), &json!({})) }

    #[test]
    fn string_comparisons() {
        assert!(eval("'true' === 'true'"));
        assert!(!eval("'pause' === 'start'"));
        assert!(eval("'' == ''"));
        assert!(eval("'x' != 'true'"));
        assert!(eval("\"a\\\"b\" === 'a\"b'"));
    }

    #[test]
    fn numbers_and_logic() {
        assert!(eval("true === true && 5 < 10 && 5 > 0"));
        assert!(!eval("true === true && 12 < 10"));
        assert!(eval("false !== true || 12 < 10"));
        assert!(eval("!false"));
        assert!(eval("'5' == 5"));
        assert!(!eval("'5' === 5"));
        assert!(eval("(1 + 2) * 3 === 9"));
        assert!(eval("'1' + 1 === '11'"));
    }

    #[test]
    fn errors_are_false() {
        assert!(!eval("abc === 'abc'"));
        assert!(!eval("${broken"));
        assert!(!eval("'unterminated"));
        assert!(!eval("1 +"));
    }

    #[test]
    fn literals_from_json() {
        assert!(eval("{\"a\":1}"));
        assert!(eval("[1,2]"));
        assert!(!eval("null"));
        assert!(!eval("undefined"));
        assert!(!eval("0"));
    }

    #[test]
    fn placeholders() {
        let vars = json!({"flag": "TRUE", "n": 3, "obj": {"a": 1}});
        assert!(evaluate(&json!("${flag}"), &vars));
        assert!(evaluate(&json!("${n} > 2"), &vars));
        assert!(evaluate(&json!("${missing} === undefined"), &vars));
        assert!(evaluate(&json!("${obj}"), &vars));
    }

    #[test]
    fn non_strings() {
        assert!(evaluate(&json!(true), &json!({})));
        assert!(!evaluate(&json!(1), &json!({})));
        assert!(!evaluate(&json!("  "), &json!({})));
    }
}
