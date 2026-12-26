//! `channel: variable` (TS VariableMacroTask): get/set persistent variables and `local_set`,
//! which evaluates an expression into the macro's own variables.
use super::{js, template};
use crate::{abstracts::macro_task::{MacroTask, TaskFuture, Variables}, database::interaction_log::interaction_of, interactions::history::track_variable, internal::log};
use serde_json::{Map, Value};

#[derive(Debug, Clone, PartialEq)]
enum Token { Literal(Value), Variable(String), Operator(&'static str), Open, Close }

const OPERATORS: [&str; 17] = ["!==", "===", "**", "&&", "||", "<=", ">=", "==", "!=", "+", "-", "*", "/", "%", "<", ">", "!"];

fn path_parts(path: &str) -> Vec<&str> { path.trim().split('.').map(str::trim).filter(|part| !part.is_empty()).collect() }

/// TS `getPathValue`: an empty path is the root itself, `None` is JS `undefined`.
fn path_value(root: &Value, path: &str) -> Option<Value> {
    let parts = path_parts(path);
    if parts.is_empty() { return Some(root.clone()); }
    template::lookup(root, &parts.join("."))
}

/// TS `setPathValue`: intermediate values that are not objects are replaced by objects.
fn set_path_value(root: &mut Map<String, Value>, path: &str, value: Value) {
    let parts = path_parts(path);
    let Some((last, parents)) = parts.split_last() else { return };
    let mut target = root;
    for part in parents {
        let entry = target.entry(part.to_string()).or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() { *entry = Value::Object(Map::new()); }
        let Value::Object(next) = entry else { return };
        target = next;
    }
    target.insert(last.to_string(), value);
}

fn tokenize(expression: &str) -> Result<Vec<Token>, String> {
    let chars: Vec<char> = expression.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0;
    let rest = |from: usize| chars[from..].iter().collect::<String>();
    while index < chars.len() {
        let current = chars[index];
        if current.is_whitespace() { index += 1; continue; }
        if current == '$' && chars.get(index + 1) == Some(&'{') {
            let end = (index + 2..chars.len()).find(|&i| chars[i] == '}').ok_or("unterminated variable placeholder")?;
            let path: String = chars[index + 2..end].iter().collect();
            if path.trim().is_empty() { return Err("empty variable placeholder".into()); }
            tokens.push(Token::Variable(path.trim().to_owned()));
            index = end + 1;
            continue;
        }
        if current == '"' || current == '\'' {
            let mut value = String::new();
            index += 1;
            let mut closed = false;
            while index < chars.len() {
                let char = chars[index];
                index += 1;
                if char == current { closed = true; break; }
                if char == '\\' {
                    let escaped = *chars.get(index).ok_or("unterminated string escape")?;
                    index += 1;
                    value.push(match escaped { 'n' => '\n', 'r' => '\r', 't' => '\t', other => other });
                    continue;
                }
                value.push(char);
            }
            if !closed { return Err("unterminated string".into()); }
            tokens.push(Token::Literal(Value::String(value)));
            continue;
        }
        if current.is_ascii_digit() || (current == '.' && chars.get(index + 1).is_some_and(char::is_ascii_digit)) {
            let mut end = index;
            while chars.get(end).is_some_and(char::is_ascii_digit) { end += 1; }
            if chars.get(end) == Some(&'.') {
                end += 1;
                while chars.get(end).is_some_and(char::is_ascii_digit) { end += 1; }
            }
            if matches!(chars.get(end), Some('e' | 'E')) {
                let mut exponent = end + 1;
                if matches!(chars.get(exponent), Some('+' | '-')) { exponent += 1; }
                if chars.get(exponent).is_some_and(char::is_ascii_digit) {
                    while chars.get(exponent).is_some_and(char::is_ascii_digit) { exponent += 1; }
                    end = exponent;
                }
            }
            let text: String = chars[index..end].iter().collect();
            tokens.push(Token::Literal(js::number(text.parse().map_err(|_| format!("invalid number {text}"))?)));
            index = end;
            continue;
        }
        let tail = rest(index);
        let keyword = [("true", Value::Bool(true)), ("false", Value::Bool(false)), ("null", Value::Null)].into_iter().find(|(word, _)| {
            tail.strip_prefix(word).is_some_and(|after| !after.chars().next().is_some_and(|c| c.is_alphanumeric() || c == '_'))
        });
        if let Some((word, value)) = keyword {
            tokens.push(Token::Literal(value));
            index += word.len();
            continue;
        }
        if let Some(operator) = OPERATORS.iter().find(|operator| tail.starts_with(**operator)) {
            tokens.push(Token::Operator(operator));
            index += operator.len();
            continue;
        }
        match current {
            '(' => tokens.push(Token::Open),
            ')' => tokens.push(Token::Close),
            _ => return Err(format!("unsupported token near {:?}", tail.chars().take(16).collect::<String>())),
        }
        index += 1;
    }
    Ok(tokens)
}

/// Recursive-descent parser that evaluates while parsing. Both sides of `&&`/`||` are
/// always evaluated, so an undefined variable on the skipped side still fails (as in TS).
struct Parser<'a> { tokens: Vec<Token>, index: usize, variables: &'a Value }

impl Parser<'_> {
    fn operator(&mut self, allowed: &[&str]) -> Option<&'static str> {
        match self.tokens.get(self.index) {
            Some(Token::Operator(operator)) if allowed.contains(operator) => { self.index += 1; Some(operator) }
            _ => None,
        }
    }

    fn describe(token: Option<&Token>) -> String {
        match token {
            None => "end of expression".into(),
            Some(Token::Literal(value)) => value.to_string(),
            Some(Token::Variable(path)) => Value::String(path.clone()).to_string(),
            Some(Token::Operator(operator)) => Value::String((*operator).into()).to_string(),
            Some(Token::Open) => "\"(\"".into(),
            Some(Token::Close) => "\")\"".into(),
        }
    }

    fn parse(&mut self) -> Result<Value, String> {
        let value = self.or()?;
        if self.index != self.tokens.len() { return Err(format!("unexpected token {}", Self::describe(self.tokens.get(self.index)))); }
        Ok(value)
    }

    fn or(&mut self) -> Result<Value, String> {
        let mut left = self.and()?;
        while self.operator(&["||"]).is_some() {
            let right = self.and()?;
            if !js::truthy(&left) { left = right; }
        }
        Ok(left)
    }

    fn and(&mut self) -> Result<Value, String> {
        let mut left = self.equality()?;
        while self.operator(&["&&"]).is_some() {
            let right = self.equality()?;
            if js::truthy(&left) { left = right; }
        }
        Ok(left)
    }

    fn equality(&mut self) -> Result<Value, String> {
        let mut left = self.comparison()?;
        while let Some(operator) = self.operator(&["==", "!=", "===", "!=="]) {
            let right = self.comparison()?;
            left = Value::Bool(match operator {
                "==" => js::loose_equal(&left, &right),
                "!=" => !js::loose_equal(&left, &right),
                "===" => js::strict_equal(&left, &right),
                _ => !js::strict_equal(&left, &right),
            });
        }
        Ok(left)
    }

    fn comparison(&mut self) -> Result<Value, String> {
        use std::cmp::Ordering::*;
        let mut left = self.additive()?;
        while let Some(operator) = self.operator(&["<", "<=", ">", ">="]) {
            let right = self.additive()?;
            let order = js::compare(&left, &right);
            left = Value::Bool(match operator {
                "<" => order == Some(Less),
                "<=" => matches!(order, Some(Less | Equal)),
                ">" => order == Some(Greater),
                _ => matches!(order, Some(Greater | Equal)),
            });
        }
        Ok(left)
    }

    fn additive(&mut self) -> Result<Value, String> {
        let mut left = self.multiplicative()?;
        while let Some(operator) = self.operator(&["+", "-"]) {
            let right = self.multiplicative()?;
            left = if operator == "+" { js::add(&left, &right) } else { js::number(js::to_number(&left) - js::to_number(&right)) };
        }
        Ok(left)
    }

    fn multiplicative(&mut self) -> Result<Value, String> {
        let mut left = self.power()?;
        while let Some(operator) = self.operator(&["*", "/", "%"]) {
            let right = self.power()?;
            let (a, b) = (js::to_number(&left), js::to_number(&right));
            left = js::number(match operator { "*" => a * b, "/" => a / b, _ => a % b });
        }
        Ok(left)
    }

    fn power(&mut self) -> Result<Value, String> {
        let left = self.unary()?;
        if self.operator(&["**"]).is_none() { return Ok(left); }
        let right = self.power()?;
        Ok(js::number(js_pow(js::to_number(&left), js::to_number(&right))))
    }

    fn unary(&mut self) -> Result<Value, String> {
        let Some(operator) = self.operator(&["!", "+", "-"]) else { return self.primary() };
        let value = self.unary()?;
        Ok(match operator {
            "!" => Value::Bool(!js::truthy(&value)),
            "+" => js::number(js::to_number(&value)),
            _ => js::number(-js::to_number(&value)),
        })
    }

    fn primary(&mut self) -> Result<Value, String> {
        let token = self.tokens.get(self.index).cloned().ok_or("unexpected end of expression")?;
        match token {
            Token::Open => {
                self.index += 1;
                let value = self.or()?;
                if self.tokens.get(self.index) != Some(&Token::Close) { return Err("missing closing parenthesis".into()); }
                self.index += 1;
                Ok(value)
            }
            Token::Literal(value) => { self.index += 1; Ok(value) }
            Token::Variable(path) => {
                self.index += 1;
                path_value(self.variables, &path).ok_or_else(|| format!("variable {path} is undefined"))
            }
            other => Err(format!("unexpected token {}", Self::describe(Some(&other)))),
        }
    }
}

/// JS `**`: unlike `powf`, `1 ** NaN` and `1 ** Infinity` are NaN.
fn js_pow(base: f64, exponent: f64) -> f64 {
    if base.abs() == 1.0 && exponent.is_infinite() { f64::NAN } else { base.powf(exponent) }
}

/// TS `evaluateLocalExpression`.
fn evaluate(expression: &Value, variables: &Value) -> Result<Value, String> {
    let Value::String(text) = expression else { return Ok(expression.clone()) };
    let trimmed = text.trim();
    if trimmed.is_empty() { return Ok(Value::String(String::new())); }
    if let Some(path) = trimmed.strip_prefix("${").and_then(|rest| rest.strip_suffix('}')).filter(|path| !path.contains('}')) {
        if !path.is_empty() {
            return path_value(variables, path).ok_or_else(|| format!("variable {} is undefined", path.trim()));
        }
    }
    if !trimmed.contains("${") && !trimmed.chars().any(|c| "+-*/%<>=!&|()".contains(c)) { return Ok(expression.clone()); }
    Parser { tokens: tokenize(trimmed)?, index: 0, variables }.parse()
}

pub struct VariableMacroTask;
impl MacroTask for VariableMacroTask {
    fn channel(&self) -> &'static str { "variable" }
    fn handle<'a>(&'a self, method: &'a str, data: Value, variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            let key = match data.get("key") { None | Some(Value::Null) => String::new(), Some(key) => js::to_string(key).trim().to_owned() };
            if key.is_empty() { log::warn(&format!("variable {method} requires key")); return Ok(()); }
            match method {
                "get" => {
                    let value = crate::variables::get(&key).await;
                    log::regular(&format!("variable get {key}={}", value.as_ref().map_or("undefined".into(), Value::to_string)));
                    match value { Some(value) => variables.set(key, value), None => { variables.remove(&key); } }
                }
                "set" => {
                    let Some(value) = data.get("value") else { log::warn("variable set requires value"); return Ok(()); };
                    let to_file = data.get("to_file") == Some(&Value::Bool(true)) || data.get("toFile") == Some(&Value::Bool(true));
                    let change = crate::variables::set(&key, value.clone(), to_file);
                    match interaction_of(variables) {
                        Some(interaction) => track_variable(&key, "", Some(interaction), change).await?,
                        None => change.await?,
                    }
                    log::regular(&format!("variable set {key}={value}"));
                    variables.set(key, value.clone());
                }
                "local_set" => {
                    let Some(expression) = data.get("expression").filter(|v| !v.is_null()).or_else(|| data.get("value")) else {
                        log::warn("variable local_set requires expression");
                        return Ok(());
                    };
                    match evaluate(expression, &variables.to_value()) {
                        Ok(value) => {
                            log::regular(&format!("variable local_set {key}={value}"));
                            variables.with(|map| set_path_value(map, &key, value));
                        }
                        Err(error) => log::warn(&format!("variable local_set {key} failed: {error}")),
                    }
                }
                other => log::warn(&format!("invalid variable method: {other}")),
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn eval(expression: &str, variables: Value) -> Result<Value, String> { evaluate(&json!(expression), &variables) }

    #[test]
    fn arithmetic_and_precedence() {
        assert_eq!(eval("1 + 2 * 3", json!({})), Ok(json!(7)));
        assert_eq!(eval("(1 + 2) * 3", json!({})), Ok(json!(9)));
        assert_eq!(eval("2 ** 3 ** 2", json!({})), Ok(json!(512)));
        assert_eq!(eval("-2 ** 2", json!({})), Ok(json!(4)));
        assert_eq!(eval("7 % 4", json!({})), Ok(json!(3)));
        assert_eq!(eval("1 / 0", json!({})), Ok(Value::Null));
    }

    #[test]
    fn variables_text_and_logic() {
        let vars = json!({"a": {"b": 4}, "name": "Bob", "n": "5"});
        assert_eq!(eval("${a.b} * 2", vars.clone()), Ok(json!(8)));
        assert_eq!(eval("'hi ' + ${name}", vars.clone()), Ok(json!("hi Bob")));
        assert_eq!(eval("${n} == 5", vars.clone()), Ok(json!(true)));
        assert_eq!(eval("${n} === 5", vars.clone()), Ok(json!(false)));
        assert_eq!(eval("${a.b} > 3 && ${name} != 'x'", vars.clone()), Ok(json!(true)));
        assert_eq!(eval("0 || 'fallback'", vars.clone()), Ok(json!("fallback")));
        assert_eq!(eval("!true", vars), Ok(json!(false)));
    }

    #[test]
    fn single_placeholder_keeps_the_value_type() {
        assert_eq!(eval("${list}", json!({"list": [1, 2]})), Ok(json!([1, 2])));
        assert_eq!(eval("${missing}", json!({})), Err("variable missing is undefined".into()));
    }

    #[test]
    fn plain_text_stays_text_and_garbage_fails() {
        assert_eq!(evaluate(&json!("hello world"), &json!({})), Ok(json!("hello world")));
        assert_eq!(evaluate(&json!(5), &json!({})), Ok(json!(5)));
        assert!(eval("1 +", json!({})).is_err());
        assert!(eval("(1", json!({})).is_err());
        assert!(eval("'open + 1", json!({})).is_err());
        assert!(eval("(1 2)", json!({})).is_err());
    }

    #[test]
    fn undefined_variable_fails_even_on_a_skipped_side() {
        assert!(eval("true || ${missing}", json!({})).is_err());
    }

    #[test]
    fn set_path_value_replaces_non_objects() {
        let mut root = json!({"a": 1, "list": [1]}).as_object().unwrap().clone();
        set_path_value(&mut root, "a.b.c", json!(2));
        set_path_value(&mut root, "list.x", json!(3));
        assert_eq!(Value::Object(root), json!({"a": {"b": {"c": 2}}, "list": {"x": 3}}));
    }
}
