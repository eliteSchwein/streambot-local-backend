use axum::{middleware::Next, body::{to_bytes, Body}, extract::{DefaultBodyLimit, FromRequest, Multipart, Query, State}, http::{header, Method, Request, StatusCode}, response::{IntoResponse, Redirect}, routing::{get, post}, Router};
use serde::Deserialize;
use crate::twitch::auth::{AuthKind, TwitchAuth};
use std::{net::SocketAddr, path::PathBuf};
use tower_http::{cors::{Any, CorsLayer}, services::{ServeDir, ServeFile}};
use crate::{config::{Config, ServerConfig}, internal::log, status};
use axum::Json;
use serde_json::{json, Value};
use super::response::respond;
use crate::abstracts::api::{Api, UploadedFile};
use std::sync::Arc;

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

/// A generated stylesheet (TS `/custom.css`, `/fonts.css`): cached for a minute; a failure is a 500 with its message.
fn stylesheet(result: Result<String, String>) -> axum::response::Response {
    match result {
        Ok(css) => ([(header::CONTENT_TYPE, "text/css; charset=utf-8"), (header::CACHE_CONTROL, "public, max-age=60")], css).into_response(),
        Err(message) => (StatusCode::INTERNAL_SERVER_ERROR, [(header::CONTENT_TYPE, "text/plain; charset=utf-8")], message).into_response(),
    }
}

async fn custom_css() -> axum::response::Response {
    let result = crate::overlay::style::compiled_css().await.map_err(|error| format!("{error:#}"));
    if let Err(message) = &result { log::warn(&format!("failed to compile custom stylesheet: {message}")); }
    stylesheet(result)
}

async fn fonts_css() -> axum::response::Response {
    stylesheet(tokio::task::spawn_blocking(crate::overlay::fonts::generated_css).await.map_err(|error| error.to_string()))
}

fn static_router() -> Router {
    let home = home();
    let user_config = home.join(".config/streambot");
    let local_share = home.join(".local/share/streambot");
    let overlay = local_share.join("stream-overlord-overlay");
    let commander = local_share.join("stream-overlord-admin/dist");

    // Serving paths from the original Express server. HTML pages of the overlay folder are
    // rendered (includes, head tags, transparent background); `/custom.css` and `/fonts.css` are generated.
    let overlay_files = overlay_files(user_config.join("streambot-overlays"), user_config.join("assets"));
    Router::new()
        .route("/", get(|| async { Redirect::temporary("/commander") }))
        .nest_service("/dist", ServeDir::new(overlay.join("dist")))
        .nest_service("/fonts", ServeDir::new(crate::overlay::style::fonts_root()))
        .route("/custom.css", get(custom_css))
        .route("/fonts.css", get(fonts_css))
        .nest_service("/compressed", ServeDir::new(user_config.join("compressed_assets")))
        .nest_service("/remote-cache", ServeDir::new(user_config.join("remote-cache")))
        .nest_service("/commander", ServeDir::new(commander.clone())
            .fallback(ServeFile::new(commander.join("index.html"))))
        .fallback_service(overlay_files)
}

/// The overlay folder: rendered HTML pages first, then its plain files, then the assets.
fn overlay_files(root: PathBuf, assets: PathBuf) -> Router {
    Router::new()
        .fallback_service(ServeDir::new(root.clone()).fallback(ServeDir::new(assets)))
        .layer(axum::middleware::from_fn_with_state(root, overlay_pages))
}

/// TS `transparentHtmlStatic`: an HTML page of the overlay folder, or on to the plain files.
async fn overlay_pages(State(root): State<PathBuf>, request: Request<Body>, next: Next) -> axum::response::Response {
    if !matches!(*request.method(), Method::GET | Method::HEAD) { return next.run(request).await; }
    let path = percent_encoding::percent_decode_str(request.uri().path()).decode_utf8_lossy().into_owned();
    let rendered = tokio::task::spawn_blocking(move || crate::overlay::html::page(&root, &path)).await.ok().flatten();
    match rendered {
        None => next.run(request).await,
        Some(Err(error)) => {
            log::warn(&format!("failed to render html template: {error}"));
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Some(Ok(html)) => {
            let body = if *request.method() == Method::HEAD { String::new() } else { html };
            ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], body).into_response()
        }
    }
}

/// The installed admin and overlay clients read these legacy section names at startup.
fn public_config(server: &ServerConfig) -> Value {
    json!({
        "websocket": {"port": server.wsport},
        "webserver": {"port": server.restport},
        "language": crate::config::settings::language(),
    })
}

#[derive(Deserialize)]
struct TwitchCallbackParams {
    code: Option<String>, exchange_code: Option<String>, auth_code: Option<String>,
    #[serde(rename="type")] auth_type: Option<String>,
    cloud_auth: Option<String>, status: Option<String>, error: Option<String>,
}

async fn twitch_auth_control() -> impl IntoResponse { cloud_auth_redirect(AuthKind::Control) }
async fn twitch_auth_message() -> impl IntoResponse { cloud_auth_redirect(AuthKind::Message) }
fn cloud_auth_redirect(kind: AuthKind) -> axum::response::Response {
    let config = match Config::load() {
        Ok(v) => v, Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response()
    };
    let auth = TwitchAuth::new(&config.twitch, &config.cloud);
    // Relative callback URL is intentionally NOT constructed from an untrusted Host header.
    // Set STREAMDING_PUBLIC_URL to the externally reachable backend base URL (http://localhost:8105 by default).
    let origin = std::env::var("STREAMDING_PUBLIC_URL")
        .unwrap_or_else(|_| format!("http://localhost:{}", config.server.restport));
    let callback = format!("{}/auth/twitch/callback?type={}", origin.trim_end_matches('/'), kind.as_str());
    match auth.cloud_auth_url(kind, &callback) {
        Ok(url) => Redirect::temporary(&url).into_response(),
        Err(err) => { log::warn(&format!("Twitch cloud authorization URL failed: {err}")); StatusCode::INTERNAL_SERVER_ERROR.into_response() }
    }
}

async fn twitch_auth_callback(Query(params): Query<TwitchCallbackParams>) -> impl IntoResponse {
    if params.status.as_deref().is_some_and(|s| s != "success") || params.error.is_some() {
        return (StatusCode::BAD_REQUEST, "Twitch cloud authentication failed").into_response();
    }
    let Some(code) = params.code.or(params.exchange_code).or(params.auth_code) else {
        return (StatusCode::BAD_REQUEST, "Missing cloud Twitch exchange code").into_response();
    };
    let kind = if params.auth_type.as_deref() == Some("message") || matches!(params.cloud_auth.as_deref(), Some("message" | "message-bot")) {
        AuthKind::Message
    } else { AuthKind::Control };
    let config = match Config::load() {
        Ok(v) => v, Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response()
    };
    let mut auth = TwitchAuth::new(&config.twitch, &config.cloud);
    if let Err(err) = auth.load().await {
        log::warn(&format!("Failed reading Twitch integration: {err}"));
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    match auth.exchange_code(kind, &code).await {
        Ok(_) => {
            log::success(&format!("Cloud Twitch {} authorization saved", kind.as_str()));
            let next_step = if kind == AuthKind::Control && crate::twitch::client().is_none() {
                "The backend will retry the connection automatically."
            } else {
                "Restart the backend to activate the new authorization."
            };
            (StatusCode::OK, format!("Twitch {} authentication successful. {next_step}", kind.as_str())).into_response()
        }
        Err(err) => {
            log::warn(&format!("Cloud Twitch exchange failed: {err}"));
            StatusCode::BAD_GATEWAY.into_response()
        }
    }
}

// Size limits apply to each request (including non-file form fields).
const MAX_BODY: usize = 32 * 1024 * 1024;
const MAX_FILE: usize = 24 * 1024 * 1024;

async fn handle_api_post(api: Arc<dyn Api>, request: Request<Body>) -> axum::response::Response {
    let content_type = request.headers().get(header::CONTENT_TYPE)
        .and_then(|header| header.to_str().ok()).unwrap_or("").to_ascii_lowercase();

    let result = if content_type.starts_with("multipart/form-data") {
        let mut multipart = match Multipart::from_request(request, &()).await {
            Ok(multipart) => multipart,
            Err(err) => return (StatusCode::BAD_REQUEST, Json(json!({"data": {"error": err.to_string()}, "status": 400}))).into_response(),
        };
        let mut data = serde_json::Map::new();
        let mut files = Vec::new();
        let mut total = 0usize;
        loop {
            let field = match multipart.next_field().await {
                Ok(field) => field,
                Err(err) => return (StatusCode::BAD_REQUEST, Json(json!({"data": {"error": err.to_string()}, "status": 400}))).into_response(),
            };
            let Some(field) = field else { break };
            let name = field.name().unwrap_or("").to_owned();
            let filename = field.file_name().map(str::to_owned);
            let media_type = field.content_type().map(str::to_owned);
            let bytes = match field.bytes().await {
                Ok(bytes) => bytes,
                Err(err) => return (StatusCode::BAD_REQUEST, Json(json!({"data": {"error": err.to_string()}, "status": 400}))).into_response(),
            };
            total = total.saturating_add(bytes.len());
            if total > MAX_BODY || (filename.is_some() && bytes.len() > MAX_FILE) {
                return (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({"data": {"error": "Upload exceeds configured size limit"}, "status": 413}))).into_response();
            }
            if filename.is_some() {
                files.push(UploadedFile { field_name: name, file_name: filename, content_type: media_type, data: bytes.to_vec() });
            } else {
                let text = match String::from_utf8(bytes.to_vec()) {
                    Ok(text) => text,
                    Err(_) => return (StatusCode::BAD_REQUEST, Json(json!({"data": {"error": "Non-file form fields must be UTF-8"}, "status": 400}))).into_response(),
                };
                // Repeated field names become arrays rather than losing data.
                match data.entry(name) {
                    serde_json::map::Entry::Vacant(entry) => { entry.insert(Value::String(text)); }
                    serde_json::map::Entry::Occupied(mut entry) => {
                        if let Value::Array(values) = entry.get_mut() { values.push(Value::String(text)); }
                        else { let previous = entry.insert(Value::Null); *entry.get_mut() = Value::Array(vec![previous, Value::String(text)]); }
                    }
                }
            }
        }
        api.handle_upload(Value::Object(data), files).await
    } else if content_type.starts_with("application/json") {
        let body = match to_bytes(request.into_body(), MAX_BODY).await {
            Ok(body) => body,
            Err(_) => return (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({"data": {"error": "Request body too large"}, "status": 413}))).into_response(),
        };
        let data: Value = match serde_json::from_slice(&body) {
            Ok(data) => data,
            Err(err) => return (StatusCode::BAD_REQUEST, Json(json!({"data": {"error": err.to_string()}, "status": 400}))).into_response(),
        };
        api.handle(data).await
    } else {
        return (StatusCode::UNSUPPORTED_MEDIA_TYPE, Json(json!({"data": {"error": "Expected application/json or multipart/form-data"}, "status": 415}))).into_response();
    };
    let code = if result.get("error").is_some() { StatusCode::BAD_REQUEST } else { StatusCode::OK };
    if api.raw_response() { return (code, Json(result)).into_response(); }
    respond(code, result).into_response()
}

pub async fn run(config: ServerConfig) -> std::io::Result<()> {
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([Method::GET, Method::POST, Method::HEAD, Method::OPTIONS])
        .allow_headers([header::CONTENT_TYPE]);
    let mut api_router = Router::new();
    for api in super::apis::all() {
        let Some(endpoint) = api.rest_endpoint() else { continue };
        let path = format!("/api/{endpoint}");
        if api.rest_post() {
            let handler = api.clone();
            api_router = api_router.route(&path, post(move |request: Request<Body>| {
                let api = handler.clone();
                async move { handle_api_post(api, request).await }
            }).layer(DefaultBodyLimit::max(MAX_BODY)));
        } else {
            let handler = api.clone();
            api_router = api_router.route(&path, get(move || {
                let api = handler.clone();
                async move {
                    let result = api.handle(json!({})).await;
                    let code = if result.get("error").is_some() { StatusCode::BAD_REQUEST } else { StatusCode::OK };
                    respond(code, result)
                }
            }));
        }
    }
    let browser_config = public_config(&config);
    let app = Router::new()
        .merge(api_router)
        .route("/status", get(|| async { respond(StatusCode::OK, status()) }))
        .route("/config.json", get(move || async move { Json(browser_config) }))
        .route("/auth/twitch/control", get(twitch_auth_control))
        .route("/auth/twitch/message", get(twitch_auth_message))
        .route("/auth/twitch/callback", get(twitch_auth_callback))
        .merge(crate::system::backup::routes())
        .merge(crate::yolobox::preview::routes())
        .merge(crate::twitch::clip_media::routes())
        .merge(crate::media::routes())
        .merge(crate::music::api::routes())
        .merge(static_router())
        .layer(cors);
    let addr = SocketAddr::from(([0,0,0,0], config.restport));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    log::success(&format!("REST/static server listening on http://{addr}"));
    axum::serve(listener, app).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_config_advertises_the_actual_ports() {
        let server = ServerConfig { restport: 18105, wsport: 18100 };
        let payload = public_config(&server);
        assert_eq!(payload["websocket"]["port"], 18100);
        assert_eq!(payload["webserver"]["port"], 18105);
        assert_eq!(payload.as_object().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn overlay_pages_are_rendered_and_other_files_served_plain() {
        let root = std::env::temp_dir().join(format!("streambot-rest-test-{}", uuid::Uuid::new_v4()));
        let (overlays, assets) = (root.join("overlays"), root.join("assets"));
        std::fs::create_dir_all(overlays.join("alerts")).unwrap();
        std::fs::create_dir_all(&assets).unwrap();
        std::fs::write(overlays.join("alerts/index.html"), "<body>alert</body>").unwrap();
        std::fs::write(overlays.join("style.css"), "a{}").unwrap();
        std::fs::write(assets.join("pic.txt"), "asset").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, overlay_files(overlays, assets)).await });
        let get = |path: &str| reqwest::get(format!("{base}{path}"));
        let page = get("/alerts").await.unwrap();
        assert_eq!(page.headers()["content-type"], "text/html; charset=utf-8");
        let html = page.text().await.unwrap();
        assert!(html.contains("data-controller=\"css\"") && html.contains("/dist/app.js") && html.contains("alert"), "{html}");
        assert_eq!(get("/style.css").await.unwrap().text().await.unwrap(), "a{}");
        assert_eq!(get("/pic.txt").await.unwrap().text().await.unwrap(), "asset");
        assert_eq!(get("/nothing").await.unwrap().status(), 404);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
