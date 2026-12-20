//! `channel: api_request` (TS ApiRequestMacroTask): an HTTP request whose parsed response body
//! is stored in the `result_variable` (default `api_response`). A failure is stored as
//! `{ok: false, status: 0, ..., error}` instead, and only `fail_on_error: true` aborts the task.
use super::js;
use crate::{abstracts::macro_task::{MacroTask, TaskFuture, Variables}, internal::log};
use anyhow::{anyhow, bail, Result};
use reqwest::{Client, Method};
use serde_json::{json, Map, Value};
use std::{sync::LazyLock, time::Duration};

static HTTP: LazyLock<Client> = LazyLock::new(Client::new);

/// First value that is not null/missing (`a ?? b ?? c`).
fn first<'a>(data: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|key| data.get(key).filter(|value| !value.is_null()))
}

fn method_of(method: &str) -> Result<Method> {
    let normalized = method.trim().to_uppercase();
    let normalized = if normalized == "UPDATE" { "PUT".to_owned() } else { normalized };
    if !["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"].contains(&normalized.as_str()) {
        bail!("unsupported api request method: {method}");
    }
    Ok(normalized.parse()?)
}

fn timeout_of(value: Option<&Value>) -> u64 {
    let timeout = value.map_or(30000.0, js::to_number);
    if !timeout.is_finite() || timeout <= 0.0 { 30000 } else { timeout.min(300_000.0) as u64 }
}

fn stringify(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(value @ (Value::Array(_) | Value::Object(_))) => value.to_string(),
        Some(value) => js::to_string(value),
    }
}

/// `key`/`name` + `value` entries of the editor, a JSON text, or a plain object.
fn entries(value: &Value) -> Vec<(String, String)> {
    match value {
        Value::Array(list) => list.iter().filter(|entry| entry.get("enabled") != Some(&Value::Bool(false))).filter_map(|entry| {
            let key = first(entry, &["key", "name"]).map(js::to_string).unwrap_or_default().trim().to_owned();
            (!key.is_empty()).then(|| (key, stringify(entry.get("value"))))
        }).collect(),
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() { return Vec::new(); }
            match serde_json::from_str::<Value>(trimmed) {
                Ok(parsed) => entries(&parsed),
                Err(_) => { log::warn(&format!("failed to parse api request object: {trimmed}")); Vec::new() }
            }
        }
        Value::Object(map) => map.iter().map(|(key, value)| (key.clone(), stringify(Some(value)))).collect(),
        _ => Vec::new(),
    }
}

fn append_query(url: &str, query: &[(String, String)]) -> Result<String> {
    if query.is_empty() { return Ok(url.to_owned()); }
    let mut parsed = url::Url::parse(url)?;
    // searchParams.set: replaces the existing values of a key
    let mut pairs: Vec<(String, String)> = parsed.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
    for (key, value) in query {
        let mut seen = false;
        pairs.retain_mut(|(existing, current)| {
            if existing != key { return true; }
            if seen { return false; }
            seen = true;
            *current = value.clone();
            true
        });
        if !seen { pairs.push((key.clone(), value.clone())); }
    }
    parsed.query_pairs_mut().clear().extend_pairs(pairs);
    Ok(parsed.to_string())
}

enum Body { Text(String), Multipart(Vec<(String, String)>) }

fn has_header(headers: &[(String, String)], name: &str) -> bool { headers.iter().any(|(key, _)| key.eq_ignore_ascii_case(name)) }

fn create_body(data: &Value, headers: &mut Vec<(String, String)>) -> Result<Option<Body>> {
    let body_type = first(data, &["body_type", "bodyType"]).map_or("json".to_owned(), |v| js::to_string(v).to_lowercase());
    let body_data = first(data, &["body_data", "bodyData", "body"]);
    let form_data = first(data, &["form_data", "formData", "form"]);
    let default_header = |headers: &mut Vec<(String, String)>, value: &str| {
        if !has_header(headers, "content-type") { headers.push(("content-type".into(), value.into())); }
    };
    Ok(match body_type.as_str() {
        "none" => None,
        "json" => {
            default_header(headers, "application/json");
            match body_data {
                Some(Value::String(text)) => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() { return Ok(None); }
                    Some(Body::Text(serde_json::from_str::<Value>(trimmed).map_or_else(|_| Value::String(text.clone()).to_string(), |parsed| parsed.to_string())))
                }
                other => other.map(|value| Body::Text(value.to_string())),
            }
        }
        "form" => {
            default_header(headers, "application/x-www-form-urlencoded;charset=UTF-8");
            let values = entries(form_data.or(body_data).unwrap_or(&Value::Null));
            Some(Body::Text(url::form_urlencoded::Serializer::new(String::new()).extend_pairs(values).finish()))
        }
        "multipart" => {
            headers.retain(|(key, _)| !key.eq_ignore_ascii_case("content-type"));
            Some(Body::Multipart(entries(form_data.or(body_data).unwrap_or(&Value::Null))))
        }
        "raw" => body_data.map(|value| Body::Text(js::to_string(value))),
        other => bail!("unsupported api request body type: {other}"),
    })
}

fn parse_body(status: u16, text: &str) -> Value {
    if status == 204 || status == 205 || text.is_empty() { return Value::Null; }
    serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned()))
}

async fn send(method: &Method, url: &str, headers: Vec<(String, String)>, body: Option<Body>, timeout: u64, fail_on_error: bool) -> Result<Value> {
    let mut request = HTTP.request(method.clone(), url).timeout(Duration::from_millis(timeout));
    for (name, value) in &headers { request = request.header(name, value); }
    request = match body {
        Some(Body::Text(text)) => request.body(text),
        Some(Body::Multipart(fields)) => request.multipart(fields.into_iter().fold(reqwest::multipart::Form::new(), |form, (key, value)| form.text(key, value))),
        None => request,
    };
    let response = request.send().await?;
    let status = response.status();
    let result = parse_body(status.as_u16(), &response.text().await?);
    if !status.is_success() && fail_on_error {
        bail!("request failed with status {} {}", status.as_u16(), status.canonical_reason().unwrap_or(""));
    }
    Ok(result)
}

pub struct ApiRequestMacroTask;
impl MacroTask for ApiRequestMacroTask {
    fn channel(&self) -> &'static str { "api_request" }
    fn handle<'a>(&'a self, method: &'a str, data: Value, variables: &'a Variables) -> TaskFuture<'a> {
        Box::pin(async move {
            let method = method_of(method)?;
            let url = data.get("url").filter(|v| !v.is_null()).map(js::to_string).unwrap_or_default().trim().to_owned();
            if url.is_empty() { log::warn(&format!("api request {method} requires url")); return Ok(()); }
            let result_key = first(&data, &["result_variable", "resultVariable"]).map_or("api_response".to_owned(), |v| js::to_string(v).trim().to_owned());
            let timeout = timeout_of(data.get("timeout"));
            let mut headers = first(&data, &["headers"]).map(entries).unwrap_or_default();
            let query = first(&data, &["query", "query_params", "queryParams"]).map(entries).unwrap_or_default();
            let request_url = append_query(&url, &query)?;
            let fail_on_error = data.get("fail_on_error") == Some(&Value::Bool(true));

            let outcome = async {
                let body = if matches!(method, Method::GET | Method::HEAD) { None } else { create_body(&data, &mut headers)? };
                log::regular(&format!("api request {method} {request_url}"));
                send(&method, &request_url, headers, body, timeout, fail_on_error).await
            }.await;
            match outcome {
                Ok(result) => {
                    if !result_key.is_empty() { variables.set(result_key, result); }
                    log::regular(&format!("api request {method} {request_url} -> done"));
                    Ok(())
                }
                Err(error) => {
                    let timed_out = error.downcast_ref::<reqwest::Error>().is_some_and(reqwest::Error::is_timeout);
                    let message = if timed_out { format!("request timed out after {timeout}ms") } else { error.to_string() };
                    let mut result = Map::new();
                    for (key, value) in [("ok", json!(false)), ("status", json!(0)), ("status_text", json!("")), ("url", json!(request_url)), ("headers", json!({})), ("body", Value::Null), ("error", json!(message))] {
                        result.insert(key.into(), value);
                    }
                    if !result_key.is_empty() { variables.set(result_key, Value::Object(result)); }
                    log::warn(&format!("api request {method} {request_url} failed: {message}"));
                    if fail_on_error { Err(anyhow!(message)) } else { Ok(()) }
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn methods() {
        assert_eq!(method_of(" post ").unwrap(), Method::POST);
        assert_eq!(method_of("update").unwrap(), Method::PUT);
        assert!(method_of("trace").is_err());
    }

    #[test]
    fn timeouts() {
        assert_eq!(timeout_of(None), 30000);
        assert_eq!(timeout_of(Some(&json!(500))), 500);
        assert_eq!(timeout_of(Some(&json!("abc"))), 30000);
        assert_eq!(timeout_of(Some(&json!(-1))), 30000);
        assert_eq!(timeout_of(Some(&json!(999999))), 300_000);
    }

    #[test]
    fn records_from_every_shape() {
        let expected = vec![("a".to_owned(), "1".to_owned()), ("b".to_owned(), "{\"x\":2}".to_owned())];
        assert_eq!(entries(&json!({"a": 1, "b": {"x": 2}})), expected);
        assert_eq!(entries(&json!("{\"a\": 1, \"b\": {\"x\": 2}}")), expected);
        assert_eq!(entries(&json!([{"key": "a", "value": 1}, {"name": "off", "value": 1, "enabled": false}, {"name": "b", "value": {"x": 2}}, {"value": 3}])), expected);
        assert!(entries(&json!("not json")).is_empty());
        assert!(entries(&json!(5)).is_empty());
    }

    #[test]
    fn query_values_replace_existing_ones() {
        assert_eq!(append_query("https://x.test/p?a=1&b=2", &[("a".into(), "9".into()), ("c".into(), "a b".into())]).unwrap(), "https://x.test/p?a=9&b=2&c=a+b");
        assert_eq!(append_query("https://x.test/p", &[]).unwrap(), "https://x.test/p");
        assert!(append_query("nope", &[("a".into(), "1".into())]).is_err());
    }

    fn body_text(data: Value) -> (Option<String>, Vec<(String, String)>) {
        let mut headers = Vec::new();
        let body = create_body(&data, &mut headers).unwrap().map(|body| match body { Body::Text(text) => text, Body::Multipart(_) => "multipart".into() });
        (body, headers)
    }

    #[test]
    fn bodies() {
        assert_eq!(body_text(json!({"body": {"a": 1}})).0.as_deref(), Some("{\"a\":1}"));
        assert_eq!(body_text(json!({"body": "{ \"a\" : 1 }"})).0.as_deref(), Some("{\"a\":1}"));
        assert_eq!(body_text(json!({"body": "hello"})).0.as_deref(), Some("\"hello\""));
        assert_eq!(body_text(json!({"body": "  "})).0, None);
        assert_eq!(body_text(json!({})).0, None);
        assert_eq!(body_text(json!({"body_type": "raw", "body": 5})).0.as_deref(), Some("5"));
        let (form, headers) = body_text(json!({"body_type": "form", "form": {"a": "x y", "b": "&"}}));
        assert_eq!(form.as_deref(), Some("a=x+y&b=%26"));
        assert_eq!(headers[0].1, "application/x-www-form-urlencoded;charset=UTF-8");
        let mut headers = vec![("Content-Type".to_owned(), "text/plain".to_owned())];
        create_body(&json!({"body": {}}), &mut headers).unwrap();
        assert_eq!(headers.len(), 1);
        assert!(create_body(&json!({"body_type": "xml"}), &mut Vec::new()).is_err());
    }

    /// Answers one request with `response` and reports what it received.
    async fn serve_once(response: &'static str) -> (String, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/path", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0; 4096];
            let read = socket.read(&mut buffer).await.unwrap();
            socket.write_all(response.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&buffer[..read]).into_owned()
        });
        (url, handle)
    }

    async fn run(method: &str, data: Value) -> (Variables, anyhow::Result<()>) {
        let variables = Variables::default();
        let result = ApiRequestMacroTask.handle(method, data, &variables).await;
        (variables, result)
    }

    #[tokio::test]
    async fn stores_the_parsed_body() {
        let (url, request) = serve_once("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 8\r\n\r\n{\"a\":1}\n").await;
        let (variables, result) = run("post", json!({"url": url, "body": {"x": 1}, "headers": {"X-Test": "yes"}, "query": {"q": "1"}})).await;
        assert!(result.is_ok());
        assert_eq!(variables.get("api_response"), Some(json!({"a": 1})));
        let request = request.await.unwrap().to_lowercase();
        assert!(request.starts_with("post /path?q=1 "), "{request}");
        assert!(request.contains("x-test: yes") && request.contains("content-type: application/json"));
        assert!(request.ends_with("{\"x\":1}"));
    }

    #[tokio::test]
    async fn failures_are_stored_and_only_fail_on_error_aborts() {
        let (url, _) = serve_once("HTTP/1.1 500 Internal Server Error\r\ncontent-length: 4\r\n\r\nboom").await;
        let (variables, result) = run("get", json!({"url": url, "result_variable": "out", "fail_on_error": true})).await;
        assert_eq!(result.unwrap_err().to_string(), "request failed with status 500 Internal Server Error");
        assert_eq!(variables.get("out").unwrap()["status"], 0);

        let (variables, result) = run("get", json!({"url": "http://127.0.0.1:1/x"})).await;
        assert!(result.is_ok());
        let stored = variables.get("api_response").unwrap();
        assert_eq!((stored["ok"].clone(), stored["status"].clone()), (json!(false), json!(0)));
        assert!(stored["error"].as_str().is_some_and(|e| !e.is_empty()));
    }

    #[tokio::test]
    async fn times_out() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let _hold = tokio::spawn(async move { let _socket = listener.accept().await; tokio::time::sleep(Duration::from_secs(5)).await; });
        let (variables, _) = run("get", json!({"url": url, "timeout": 100})).await;
        assert_eq!(variables.get("api_response").unwrap()["error"], "request timed out after 100ms");
    }

    #[test]
    fn response_bodies() {
        assert_eq!(parse_body(204, "x"), Value::Null);
        assert_eq!(parse_body(200, ""), Value::Null);
        assert_eq!(parse_body(200, "{\"a\":1}"), json!({"a": 1}));
        assert_eq!(parse_body(200, "plain"), json!("plain"));
    }
}
