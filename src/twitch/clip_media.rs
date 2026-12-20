//! `GET /api/random-clips/media/<clipId>` (TS `api/Twitch/RandomClipsMediaApi.ts`): the video of a
//! Twitch clip for the overlay's random clip player. Twitch's web GraphQL gives the playback token and
//! the qualities of the clip; the best one is streamed through (with `Range` support) because the CDN
//! does not allow other origins to load it.
use axum::{body::Body, extract::Path, http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode}, response::{IntoResponse, Response}, routing::get, Json, Router};
use serde_json::{json, Value};
use std::{sync::LazyLock, time::Duration};

/// The client id of Twitch's own web frontend and the persisted query that resolves clip playback.
const WEB_CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";
const CLIP_QUERY_HASH: &str = "993d9a5131f15a37bd16f32342c44ed1e0b1a9b968c6afdb662d2cddd595f6c5";
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36";

#[cfg(not(test))]
fn gql_url() -> String { "https://gql.twitch.tv/gql".to_owned() }

/// The tests never ask Twitch: they get a fake server's address, or a port nothing listens on.
#[cfg(test)]
pub static TEST_GQL: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

#[cfg(test)]
fn gql_url() -> String { TEST_GQL.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_else(|| "http://127.0.0.1:9/gql".to_owned()) }

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| reqwest::Client::builder().connect_timeout(Duration::from_secs(10)).build().unwrap_or_default());

pub fn routes() -> Router { Router::new().route("/api/random-clips/media/{clip_id}", get(media)) }

fn error(status: StatusCode, message: &str) -> Response { (status, Json(json!({"error": true, "message": message}))).into_response() }

/// `parseInt(text, 10) || 0`
fn leading_int(value: &Value) -> f64 {
    let text = crate::macros::js::to_string(value);
    let digits: String = text.trim().chars().enumerate().take_while(|(index, ch)| ch.is_ascii_digit() || (*index == 0 && matches!(ch, '-' | '+'))).map(|(_, ch)| ch).collect();
    digits.parse::<f64>().unwrap_or(0.0)
}

/// `parseFloat(text) || 0`
fn leading_float(value: &Value) -> f64 {
    let text = crate::macros::js::to_string(value);
    let text = text.trim();
    (1..=text.len()).rev().filter(|end| text.is_char_boundary(*end)).find_map(|end| text[..end].parse::<f64>().ok().filter(|number| number.is_finite())).unwrap_or(0.0)
}

/// Resolution first, then frame rate.
fn quality_score(quality: &Value) -> f64 { leading_int(quality.get("quality").filter(|value| !value.is_null()).unwrap_or(&json!("0"))) * 1000.0 + leading_float(quality.get("frameRate").filter(|value| !value.is_null()).unwrap_or(&json!("0"))) }

/// The CDN URL of the best quality, with the playback token when the URL does not carry one already.
async fn resolve_media_url(clip_id: &str) -> Option<String> {
    use crate::internal::log;
    let request = CLIENT.post(gql_url())
        .header("Client-ID", WEB_CLIENT_ID).header("Content-Type", "application/json").header("Accept", "application/json")
        .header("Origin", "https://clips.twitch.tv")
        .header("Referer", format!("https://clips.twitch.tv/{}", urlencoding_component(clip_id)))
        .header("User-Agent", USER_AGENT)
        .body(json!({"operationName": "VideoAccessToken_Clip", "variables": {"slug": clip_id, "platform": "web"},
            "extensions": {"persistedQuery": {"version": 1, "sha256Hash": CLIP_QUERY_HASH}}}).to_string());
    let response = match request.send().await {
        Ok(response) => response,
        Err(error) => { log::warn(&format!("Twitch GQL clip request failed for {clip_id}: {}", error.without_url())); return None; }
    };
    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        let snippet: String = body.chars().take(500).collect();
        log::warn(&format!("Twitch GQL clip request failed for {clip_id}: {} {}{}", status.as_u16(), status.canonical_reason().unwrap_or(""), if snippet.is_empty() { String::new() } else { format!(" - {snippet}") }));
        return None;
    }
    let result: Value = response.json().await.unwrap_or(Value::Null);
    if let Some(errors) = result["errors"].as_array().filter(|errors| !errors.is_empty()) {
        log::warn(&format!("Twitch GQL returned errors for {clip_id}: {}", errors.iter().map(|error| error["message"].as_str().unwrap_or("unknown error")).collect::<Vec<_>>().join("; ")));
    }
    let clip = &result["data"]["clip"];
    if clip.is_null() { log::warn(&format!("Twitch GQL returned no clip for {clip_id}")); return None; }
    let mut qualities: Vec<&Value> = clip["videoQualities"].as_array().into_iter().flatten().filter(|quality| quality["sourceURL"].as_str().is_some_and(|url| !url.is_empty())).collect();
    qualities.sort_by(|a, b| quality_score(b).partial_cmp(&quality_score(a)).unwrap_or(std::cmp::Ordering::Equal));
    let Some(best) = qualities.first() else { log::warn(&format!("Twitch GQL returned no playable qualities for {clip_id}")); return None };
    let Ok(mut url) = reqwest::Url::parse(best["sourceURL"].as_str().unwrap_or_default()) else { log::warn(&format!("Twitch GQL returned invalid source URL for {clip_id}")); return None };
    let token = &clip["playbackAccessToken"];
    let (signature, value) = (token["signature"].as_str().filter(|text| !text.is_empty()), token["value"].as_str().filter(|text| !text.is_empty()));
    let has = |name: &str| url.query_pairs().any(|(key, _)| key == name);
    if let (Some(signature), Some(value), false, false) = (signature, value, has("sig"), has("token")) {
        url.query_pairs_mut().append_pair("sig", signature).append_pair("token", value);
    }
    Some(url.to_string())
}

/// JS `encodeURIComponent`.
fn urlencoding_component(text: &str) -> String {
    use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
    const KEEP: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'!').remove(b'~').remove(b'*').remove(b'\'').remove(b'(').remove(b')');
    utf8_percent_encode(text, KEEP).to_string()
}

async fn media(Path(clip_id): Path<String>, request_headers: HeaderMap) -> Response {
    use crate::internal::log;
    let clip_id = clip_id.trim().to_owned();
    if clip_id.is_empty() { return error(StatusCode::BAD_REQUEST, "missing clip id"); }
    let Some(url) = resolve_media_url(&clip_id).await else { return error(StatusCode::BAD_GATEWAY, "unable to resolve Twitch clip media") };
    let mut upstream = CLIENT.get(url).header("Accept", "*/*").header("User-Agent", USER_AGENT).header("Referer", "https://clips.twitch.tv/").header("Origin", "https://clips.twitch.tv");
    if let Some(range) = request_headers.get(header::RANGE) { upstream = upstream.header(header::RANGE, range); }
    let upstream = match upstream.send().await {
        Ok(response) => response,
        Err(failure) => { log::error(&format!("random clip media failed for {clip_id}")); log::error(&failure.without_url().to_string()); return error(StatusCode::INTERNAL_SERVER_ERROR, "failed to load Twitch clip media"); }
    };
    let status = upstream.status();
    if !status.is_success() && status != StatusCode::PARTIAL_CONTENT {
        let body = upstream.text().await.unwrap_or_default();
        let snippet: String = body.chars().take(300).collect();
        log::warn(&format!("Twitch clip CDN returned {} {}{}", status.as_u16(), status.canonical_reason().unwrap_or(""), if snippet.is_empty() { String::new() } else { format!(" - {snippet}") }));
        return status.into_response();
    }
    let mut headers = HeaderMap::new();
    for name in [header::CONTENT_TYPE, header::CONTENT_LENGTH, header::CONTENT_RANGE, header::ACCEPT_RANGES, header::ETAG, header::LAST_MODIFIED] {
        if let Some(value) = upstream.headers().get(&name) { headers.insert(HeaderName::from(name), value.clone()); }
    }
    // `Access-Control-Allow-Origin` comes from the server's CORS layer; setting it here too would send it twice.
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=300"));
    headers.insert(HeaderName::from_static("cross-origin-resource-policy"), HeaderValue::from_static("cross-origin"));
    (status, headers, Body::from_stream(upstream.bytes_stream())).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::integrations::TEST_SERIAL;
    use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::TcpListener};

    /// Fake Twitch on one port: `/gql` answers `gql(port)`, the other paths answer like a CDN. Every request is recorded.
    async fn fake(gql: impl Fn(u16) -> Value) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen, gql) = (std::sync::Arc::new(std::sync::Mutex::new(Vec::new())), gql(port));
        let recorded = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { return };
                let (recorded, gql) = (recorded.clone(), gql.clone());
                tokio::spawn(async move {
                    let mut buffer = vec![0u8; 8192];
                    let read = stream.read(&mut buffer).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                    let line = request.lines().next().unwrap_or("").to_owned();
                    recorded.lock().unwrap().push(request.clone());
                    let reply = if line.starts_with("POST /gql") {
                        let body = gql.to_string();
                        format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
                    } else if line.contains("/gone.mp4") {
                        "HTTP/1.1 403 Forbidden\r\ncontent-length: 4\r\nconnection: close\r\n\r\nnope".to_owned()
                    } else if request.to_lowercase().contains("range: bytes=2-") {
                        "HTTP/1.1 206 Partial Content\r\ncontent-type: video/mp4\r\ncontent-range: bytes 2-5/6\r\ncontent-length: 4\r\naccept-ranges: bytes\r\netag: \"e\"\r\nconnection: close\r\n\r\ncdef".to_owned()
                    } else {
                        "HTTP/1.1 200 OK\r\ncontent-type: video/mp4\r\ncontent-length: 6\r\naccept-ranges: bytes\r\nconnection: close\r\n\r\nabcdef".to_owned()
                    };
                    let _ = stream.write_all(reply.as_bytes()).await;
                });
            }
        });
        (port, seen)
    }

    /// A GQL answer with several qualities; the best one is `file` (1080p60) with `query` on its URL.
    fn qualities(port: u16, file: &str, query: &str) -> Value {
        json!({"data": {"clip": {"playbackAccessToken": {"signature": "SIG", "value": "TOK"}, "videoQualities": [
            {"quality": "360", "frameRate": 30, "sourceURL": format!("http://127.0.0.1:{port}/low.mp4")},
            {"quality": "1080", "frameRate": "60", "sourceURL": format!("http://127.0.0.1:{port}/{file}{query}")},
            {"quality": "1080", "frameRate": 30, "sourceURL": format!("http://127.0.0.1:{port}/other.mp4")},
            {"quality": "720", "sourceURL": ""}]}}})
    }

    async fn point_at(port: u16) { *TEST_GQL.lock().unwrap() = Some(format!("http://127.0.0.1:{port}/gql")); }

    #[test]
    fn qualities_are_scored_by_resolution_then_frame_rate() {
        assert_eq!(quality_score(&json!({"quality": "720p", "frameRate": "59.94"})), 720_059.94);
        assert_eq!(quality_score(&json!({"frameRate": 30})), 30.0);
        assert_eq!(quality_score(&json!({"quality": "x", "frameRate": "y"})), 0.0);
        assert_eq!(urlencoding_component("a b/ü"), "a%20b%2F%C3%BC");
    }

    #[tokio::test]
    async fn the_tests_never_ask_twitch() {
        let _serial = TEST_SERIAL.lock().await;
        *TEST_GQL.lock().unwrap() = None;
        assert!(gql_url().starts_with("http://127.0.0.1:9"));
        assert_eq!(media(Path("abc".into()), HeaderMap::new()).await.status(), StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn the_best_quality_is_streamed_with_range_support() {
        let _serial = TEST_SERIAL.lock().await;
        let (port, seen) = fake(|port| qualities(port, "best.mp4", "")).await;
        point_at(port).await;
        let response = media(Path(" clip1 ".into()), HeaderMap::new()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let shown = |response: &Response, name: &str| response.headers()[name].to_str().unwrap().to_owned();
        assert_eq!((shown(&response, "content-type"), shown(&response, "cache-control"), shown(&response, "cross-origin-resource-policy")), ("video/mp4".to_owned(), "public, max-age=300".to_owned(), "cross-origin".to_owned()));
        assert!(response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(), "the CORS layer sets it");
        assert_eq!(axum::body::to_bytes(response.into_body(), 100).await.unwrap(), "abcdef");
        let mut range = HeaderMap::new();
        range.insert(header::RANGE, "bytes=2-".parse().unwrap());
        let partial = media(Path("clip1".into()), range).await;
        assert_eq!((partial.status(), shown(&partial, "content-range"), shown(&partial, "etag")), (StatusCode::PARTIAL_CONTENT, "bytes 2-5/6".to_owned(), "\"e\"".to_owned()));
        assert_eq!(axum::body::to_bytes(partial.into_body(), 100).await.unwrap(), "cdef");
        let requests = seen.lock().unwrap().clone();
        assert!(requests[0].contains("\"slug\":\"clip1\"") && requests[0].to_lowercase().contains("client-id: kimne78kx3ncx6brgo4mv6wki5h1ko"), "{}", requests[0]);
        assert!(requests[1].starts_with("GET /best.mp4?sig=SIG&token=TOK "), "{}", requests[1]);
        assert!(requests[1].to_lowercase().contains("referer: https://clips.twitch.tv/"));
        assert!(requests[3].to_lowercase().contains("range: bytes=2-"));
        *TEST_GQL.lock().unwrap() = None;
    }

    #[tokio::test]
    async fn a_url_with_its_own_token_is_left_alone_and_failures_have_their_status() {
        let _serial = TEST_SERIAL.lock().await;
        let (port, seen) = fake(|port| qualities(port, "best.mp4", "?token=own")).await;
        point_at(port).await;
        assert_eq!(media(Path("c".into()), HeaderMap::new()).await.status(), StatusCode::OK);
        assert!(seen.lock().unwrap()[1].starts_with("GET /best.mp4?token=own "));
        let (port, _) = fake(|port| qualities(port, "gone.mp4", "")).await;
        point_at(port).await;
        let refused = media(Path("c".into()), HeaderMap::new()).await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert!(axum::body::to_bytes(refused.into_body(), 100).await.unwrap().is_empty());
        let (port, _) = fake(|_| json!({"data": {"clip": null}})).await;
        point_at(port).await;
        assert_eq!(media(Path("c".into()), HeaderMap::new()).await.status(), StatusCode::BAD_GATEWAY);
        let (port, _) = fake(|_| json!({"data": {"clip": {"videoQualities": [{"quality": "1", "sourceURL": ""}]}}})).await;
        point_at(port).await;
        assert_eq!(media(Path("c".into()), HeaderMap::new()).await.status(), StatusCode::BAD_GATEWAY);
        *TEST_GQL.lock().unwrap() = None;
    }

    #[tokio::test]
    async fn behind_the_cors_layer_the_origin_header_is_sent_exactly_once() {
        let _serial = TEST_SERIAL.lock().await;
        let (port, _) = fake(|port| qualities(port, "best.mp4", "")).await;
        point_at(port).await;
        let cors = tower_http::cors::CorsLayer::new().allow_origin(tower_http::cors::Any).allow_methods([axum::http::Method::GET]);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move { let _ = axum::serve(listener, routes().layer(cors)).await; });
        let response = reqwest::Client::new().get(format!("http://127.0.0.1:{server}/api/random-clips/media/clip1")).header("Origin", "http://overlay.local").send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers().get_all("access-control-allow-origin").iter().count(), 1);
        assert_eq!(response.bytes().await.unwrap(), "abcdef");
        task.abort();
        *TEST_GQL.lock().unwrap() = None;
    }
}
