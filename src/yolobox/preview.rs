//! The preview proxy (TS `clients/webserver/api/Yolobox/YoloboxPreviewApi.ts` and the cloud action
//! `yolobox.preview`): files of the device's own web server (`http://<device>:8080/<target>`), for
//! the panel's live view. Only paths below the device are allowed.
use axum::{body::Bytes, http::{header, HeaderMap, HeaderName, StatusCode}, response::{IntoResponse, Response}, routing::post, Json, Router};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::{sync::LazyLock, time::Duration};
use tokio::time::timeout;

const PREVIEW_TIMEOUT: Duration = Duration::from_secs(8);

#[cfg(not(test))]
fn http_port() -> u16 { 8080 }

#[cfg(test)]
pub static TEST_HTTP_PORT: std::sync::Mutex<u16> = std::sync::Mutex::new(9);

#[cfg(test)]
fn http_port() -> u16 { *TEST_HTTP_PORT.lock().unwrap_or_else(|e| e.into_inner()) }

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| reqwest::Client::builder().connect_timeout(PREVIEW_TIMEOUT).build().unwrap_or_default());

pub fn routes() -> Router { Router::new().route("/api/yolobox/preview", post(preview)) }

/// The target without leading slashes, or `None` for anything that could leave the device
/// (absolute URLs, backslashes, `..`).
fn clean_target(target: &str) -> Option<String> {
    let target = target.trim().trim_start_matches('/');
    let lower = target.to_ascii_lowercase();
    let absolute = lower.starts_with("http://") || lower.starts_with("https://") || target.contains("://");
    if absolute || target.contains('\\') || target.starts_with("..") || target.contains("../") { return None; }
    Some(target.to_owned())
}

/// `http://<ip>:8080/<path>?<query>`. As in JS `split("?", 2)`, a second `?` ends the query.
fn upstream_url(target: &str, ip: &str) -> Option<reqwest::Url> {
    let mut url = reqwest::Url::parse(&format!("http://{ip}:{}/", http_port())).ok()?;
    let mut parts = target.split('?');
    url.set_path(&format!("/{}", parts.next().unwrap_or("")));
    if let Some(query) = parts.next().filter(|query| !query.is_empty()) { url.set_query(Some(query)); }
    Some(url)
}

enum Failure { Timeout, Failed }

/// The answer of the device. Only the time to the first headers is limited, like TS.
async fn fetch(url: reqwest::Url) -> Result<(StatusCode, HeaderMap, Bytes), Failure> {
    let response = match timeout(PREVIEW_TIMEOUT, CLIENT.get(url).send()).await {
        Err(_) => return Err(Failure::Timeout),
        Ok(Err(error)) => return Err(if error.is_timeout() { Failure::Timeout } else { Failure::Failed }),
        Ok(Ok(response)) => response,
    };
    let (status, headers) = (response.status(), response.headers().clone());
    let body = response.bytes().await.map_err(|_| Failure::Failed)?;
    Ok((status, headers, body))
}

fn error(status: StatusCode, message: &str) -> Response { (status, Json(json!({"error": message}))).into_response() }

/// `POST /api/yolobox/preview` with `{target}`: the device's answer, status and some headers included.
async fn preview(body: Bytes) -> Response {
    let data: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    let Some(target) = data.get("target").filter(|target| crate::macros::js::truthy(target)) else { return error(StatusCode::BAD_REQUEST, "Target is required") };
    let Some(target) = clean_target(&crate::macros::js::to_string(target)) else { return error(StatusCode::BAD_REQUEST, "Invalid target") };
    let Some(url) = upstream_url(&target, &super::get_ip()) else { return error(StatusCode::BAD_GATEWAY, "Upstream request failed") };
    match fetch(url).await {
        Err(Failure::Timeout) => error(StatusCode::GATEWAY_TIMEOUT, "Upstream request timed out"),
        Err(Failure::Failed) => error(StatusCode::BAD_GATEWAY, "Upstream request failed"),
        Ok((status, headers, body)) => {
            let mut response = (status, body).into_response();
            for name in [header::CONTENT_TYPE, header::CONTENT_LENGTH, header::CACHE_CONTROL, header::ETAG, header::LAST_MODIFIED] {
                if let Some(value) = headers.get(&name).filter(|value| !value.is_empty()) { response.headers_mut().insert(HeaderName::from(name), value.clone()); }
            }
            response
        }
    }
}

/// The cloud action `yolobox.preview`: the same file as `{content_type, etag?, last_modified?, base64}`.
pub async fn remote(params: &Value) -> Result<Value, String> {
    let target = params.get("target").filter(|target| !target.is_null()).map(crate::macros::js::to_string).unwrap_or_default();
    let target = target.trim().trim_start_matches('/').to_owned();
    if target.is_empty() && params.get("target").is_none_or(|target| crate::macros::js::to_string(target).trim().is_empty()) { return Err("target is required".into()); }
    let target = clean_target(&target).ok_or("invalid Yolobox preview target")?;
    let ip = super::get_ip();
    if ip.trim().is_empty() { return Err("Yolobox IP is required".into()); }
    let url = upstream_url(&target, ip.trim()).ok_or("Invalid URL")?;
    let (status, headers, body) = fetch(url).await.map_err(|failure| match failure { Failure::Timeout => "This operation was aborted", Failure::Failed => "fetch failed" })?;
    if !status.is_success() { return Err(format!("Yolobox preview returned {}", status.as_u16())); }
    let header = |name: HeaderName| headers.get(name).and_then(|value| value.to_str().ok()).map(str::to_owned);
    let mut result = serde_json::Map::new();
    result.insert("content_type".into(), json!(header(header::CONTENT_TYPE).unwrap_or_else(|| "application/octet-stream".into())));
    if let Some(etag) = header(header::ETAG) { result.insert("etag".into(), json!(etag)); }
    if let Some(modified) = header(header::LAST_MODIFIED) { result.insert("last_modified".into(), json!(modified)); }
    result.insert("base64".into(), json!(STANDARD.encode(&body)));
    Ok(Value::Object(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::integrations::TEST_SERIAL;
    use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::TcpListener};

    /// A tiny web server: records the request lines, answers 200 with a header set, 404 for `/missing`.
    async fn web_server() -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { return };
                let recorded = recorded.clone();
                tokio::spawn(async move {
                    let mut buffer = vec![0u8; 4096];
                    let read = stream.read(&mut buffer).await.unwrap_or(0);
                    let line = String::from_utf8_lossy(&buffer[..read]).lines().next().unwrap_or("").to_owned();
                    let reply = if line.contains("/missing") { "HTTP/1.1 404 Not Found\r\ncontent-length: 2\r\nconnection: close\r\n\r\nno".to_owned() }
                        else { "HTTP/1.1 200 OK\r\ncontent-type: image/jpeg\r\netag: \"abc\"\r\nx-other: 1\r\ncontent-length: 3\r\nconnection: close\r\n\r\njpg".to_owned() };
                    recorded.lock().unwrap().push(line);
                    let _ = stream.write_all(reply.as_bytes()).await;
                });
            }
        });
        (port, seen)
    }

    #[test]
    fn targets_cannot_leave_the_device() {
        assert_eq!(clean_target("  //snap/1.jpg?x=1 ").as_deref(), Some("snap/1.jpg?x=1"));
        for bad in ["http://evil/x", "HTTPS://evil", "a://b", "a\\b", "../x", "a/../b", "..x"] { assert_eq!(clean_target(bad), None, "{bad}"); }
        let url = |target: &str, ip: &str| upstream_url(target, ip).map(|url| url.to_string());
        assert_eq!(url("snap/1.jpg?x=1&y=2", "10.0.0.5").as_deref(), Some("http://10.0.0.5:9/snap/1.jpg?x=1&y=2"));
        assert_eq!(url("a?b?c", "10.0.0.5").as_deref(), Some("http://10.0.0.5:9/a?b"));
        assert_eq!(url("a?", "10.0.0.5").as_deref(), Some("http://10.0.0.5:9/a"));
        assert_eq!(url("a", ""), None);
    }

    #[tokio::test]
    async fn the_device_answer_is_forwarded() {
        let _serial = TEST_SERIAL.lock().await;
        let (port, seen) = web_server().await;
        *TEST_HTTP_PORT.lock().unwrap() = port;
        let _device = crate::yolobox::fake_connected(json!({}));
        super::super::client().device = "127.0.0.1".into();
        let answer = |body: Value| async move { preview(Bytes::from(body.to_string())).await };

        assert_eq!(answer(json!({})).await.status(), StatusCode::BAD_REQUEST);
        assert_eq!(answer(json!({"target": "http://x"})).await.status(), StatusCode::BAD_REQUEST);
        let response = answer(json!({"target": "/snapshot/1.jpg?q=1"})).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/jpeg");
        assert_eq!(response.headers()[header::ETAG], "\"abc\"");
        assert!(response.headers().get("x-other").is_none());
        assert_eq!(axum::body::to_bytes(response.into_body(), 100).await.unwrap(), "jpg");
        assert_eq!(answer(json!({"target": "missing"})).await.status(), StatusCode::NOT_FOUND);
        assert_eq!(seen.lock().unwrap()[0], "GET /snapshot/1.jpg?q=1 HTTP/1.1");

        let remote_answer = remote(&json!({"target": "/snapshot/1.jpg"})).await.unwrap();
        assert_eq!(remote_answer, json!({"content_type": "image/jpeg", "etag": "\"abc\"", "base64": "anBn"}));
        assert_eq!(remote(&json!({"target": "missing"})).await.unwrap_err(), "Yolobox preview returned 404");
        assert_eq!(remote(&json!({"target": "../x"})).await.unwrap_err(), "invalid Yolobox preview target");
        assert_eq!(remote(&json!({})).await.unwrap_err(), "target is required");

        super::super::client().device.clear();
        assert_eq!(answer(json!({"target": "a"})).await.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(remote(&json!({"target": "a"})).await.unwrap_err(), "Yolobox IP is required");
        *TEST_HTTP_PORT.lock().unwrap() = 9;
    }
}
