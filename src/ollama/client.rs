//! HTTP to Ollama and the OpenAI-compatible servers (TS axios instances). The API key is only ever put in the
//! `Authorization` header; it is not part of any error text.
use crate::macros::js;
use reqwest::Method;
use serde_json::Value;
use std::{sync::LazyLock, time::Duration};

pub const LOCAL_URL: &str = "http://127.0.0.1:11434";
pub const LOCAL_HOST: &str = "127.0.0.1:11434";
/// Requests that are not a chat give up after this long.
pub const NON_CHAT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(reqwest::Client::new);

/// The tests talk to a local fake server, never to a real Ollama.
#[cfg(test)]
pub static LOCAL_OVERRIDE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn local_url() -> String {
    #[cfg(test)]
    if let Some(url) = LOCAL_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()).clone() { return url; }
    LOCAL_URL.to_owned()
}

#[derive(Clone)]
pub struct Api { base: String, key: String }

impl Api {
    /// TS `getOllamaApi`: the external server, or the managed one on this machine.
    pub fn ollama(section: &Value) -> Result<Self, String> {
        let external = super::is_external_ollama(section);
        let config = section.get("external_ollama").cloned().unwrap_or(Value::Null);
        let base = if external { super::config::text(&config, "url").trim_end_matches('/').to_owned() } else { local_url() };
        if external && base.is_empty() { return Err("external ollama URL is not configured".into()); }
        Ok(Self { base, key: if external { super::config::text(&config, "api_key") } else { String::new() } })
    }

    /// TS `getOpenAiApi`.
    pub fn openai(section: &Value) -> Result<Self, String> {
        let config = section.get("external_openai").cloned().unwrap_or(Value::Null);
        let base = super::config::text(&config, "url").trim_end_matches('/').to_owned();
        if base.is_empty() { return Err("OpenAI-compatible API URL is not configured".into()); }
        Ok(Self { base, key: super::config::text(&config, "api_key") })
    }

    /// `timeout`: `Some(0)` = none, `None` = the default of 30 s.
    fn builder(&self, method: Method, path: &str, timeout: Option<Duration>) -> reqwest::RequestBuilder {
        let mut request = CLIENT.request(method, format!("{}{path}", self.base));
        if !self.key.is_empty() { request = request.bearer_auth(&self.key); }
        match timeout.unwrap_or(DEFAULT_TIMEOUT) { limit if limit.is_zero() => request, limit => request.timeout(limit) }
    }

    pub async fn request(&self, method: Method, path: &str, params: Option<&Value>, body: Option<&Value>, timeout: Option<Duration>) -> Result<Value, String> {
        let mut request = self.builder(method, path, timeout);
        if let Some(Value::Object(params)) = params {
            let pairs: Vec<(String, String)> = params.iter().filter(|(_, value)| !value.is_null()).map(|(key, value)| (key.clone(), js::to_string(value))).collect();
            request = request.query(&pairs);
        }
        if let Some(body) = body.filter(|body| !body.is_null()) { request = request.json(body); }
        let response = request.send().await.map_err(describe)?;
        let status = response.status();
        let text = response.text().await.map_err(describe)?;
        let parsed = serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text));
        if status.is_success() { return Ok(parsed); }
        Err(error_message(&parsed).unwrap_or_else(|| format!("Request failed with status code {}", status.as_u16())))
    }

    pub async fn get(&self, path: &str, timeout: Option<Duration>) -> Result<Value, String> { self.request(Method::GET, path, None, None, timeout).await }
    pub async fn post(&self, path: &str, body: &Value, timeout: Option<Duration>) -> Result<Value, String> { self.request(Method::POST, path, None, Some(body), timeout).await }

    /// A streamed response (`/api/pull`): `on_line` gets every line; no timeout.
    pub async fn stream_lines(&self, path: &str, body: &Value, mut on_line: impl FnMut(&str)) -> Result<(), String> {
        let mut response = self.builder(Method::POST, path, Some(Duration::ZERO)).json(body).send().await.map_err(describe)?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.map_err(describe)?;
            let parsed = serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text));
            return Err(error_message(&parsed).unwrap_or_else(|| format!("Request failed with status code {}", status.as_u16())));
        }
        let mut buffer: Vec<u8> = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(describe)? {
            buffer.extend_from_slice(&chunk);
            while let Some(end) = buffer.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = buffer.drain(..=end).collect();
                on_line(&String::from_utf8_lossy(&line));
            }
        }
        if !buffer.is_empty() { on_line(&String::from_utf8_lossy(&buffer)); }
        Ok(())
    }
}

/// `response.data.error ?? response.data.message`
fn error_message(body: &Value) -> Option<String> {
    ["error", "message"].iter().find_map(|key| body.get(*key).filter(|v| !v.is_null())).map(js::to_string)
}

/// The text of a transport error: reqwest words it as "error sending request for url (…)"; the URL goes without
/// user, password, query and fragment (a server URL may carry credentials).
fn describe(error: reqwest::Error) -> String {
    use std::error::Error;
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source { text.push_str(": "); text.push_str(&cause.to_string()); source = cause.source(); }
    if let Some(url) = error.url() {
        let mut plain = url.clone();
        let _ = plain.set_username("");
        let _ = plain.set_password(None);
        plain.set_query(None);
        plain.set_fragment(None);
        text = text.replace(url.as_str(), plain.as_str());
    }
    text
}

#[cfg(test)]
pub mod fake {
    //! A tiny HTTP server for the tests: answers each request with the next canned response and records the
    //! request head and body.
    use std::sync::{Arc, Mutex};
    use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::TcpListener};

    pub struct Server { pub url: String, pub requests: Arc<Mutex<Vec<String>>> }

    /// `responses`: `(status, content-type, body)` per request, the last one repeats.
    pub async fn serve(responses: Vec<(u16, &'static str, String)>) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        tokio::spawn(async move {
            let mut index = 0;
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                let (status, kind, body) = responses[index.min(responses.len() - 1)].clone();
                index += 1;
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut data = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        let Ok(read) = socket.read(&mut chunk).await else { return };
                        if read == 0 { break; }
                        data.extend_from_slice(&chunk[..read]);
                        let text = String::from_utf8_lossy(&data).into_owned();
                        if let Some(head_end) = text.find("\r\n\r\n") {
                            let length = text[..head_end].lines().find_map(|line| line.to_lowercase().strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok())).unwrap_or(0);
                            if data.len() >= head_end + 4 + length { break; }
                        }
                    }
                    seen.lock().unwrap().push(String::from_utf8_lossy(&data).into_owned());
                    let reply = format!("HTTP/1.1 {status} X\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                    let _ = socket.write_all(reply.as_bytes()).await;
                });
            }
        });
        Server { url, requests }
    }
}
