//! Browser routes for the cloud-brokered Twitch authorization flow.
use crate::{config::Config, internal::log, twitch::auth::{AuthKind, TwitchAuth}};
use axum::{
    Router,
    extract::{OriginalUri, Query, State},
    http::{HeaderMap, StatusCode, header, uri::Authority},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use serde::Deserialize;
use std::{collections::HashMap, net::IpAddr, sync::{Arc, Mutex}, time::{Duration, Instant}};
use url::Url;
use uuid::Uuid;

const SESSION_COOKIE: &str = "streambot_twitch_auth";
const SESSION_TTL: Duration = Duration::from_secs(600);
const DEFAULT_RETURN: &str = "/commander/";
const CALLBACK: &str = "/auth/twitch/callback";
const LEGACY: &str = "/api/auth/twitch";
const CONNECTION_CALLBACK: &str = "/api/connection/callback/twitch";

#[derive(Clone)]
struct Routes {
    auth: TwitchAuth,
    public_origin: Option<String>,
    port: u16,
    pending: Arc<Mutex<HashMap<Uuid, Pending>>>,
}

struct Pending {
    browser: Uuid,
    kind: AuthKind,
    callback: &'static str,
    return_to: Option<String>,
    expires: Instant,
}

#[derive(Default, Deserialize)]
struct Params {
    #[serde(rename = "type")]
    kind: Option<String>,
    account: Option<String>,
    auth: Option<String>,
    #[serde(rename = "returnTo", alias = "return_to")]
    return_to: Option<String>,
    state: Option<Uuid>,
    code: Option<String>,
    exchange_code: Option<String>,
    auth_code: Option<String>,
    cloud_auth: Option<String>,
    status: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

impl Params {
    fn code(&self) -> Option<&str> {
        [&self.code, &self.exchange_code, &self.auth_code].into_iter()
            .filter_map(|field| field.as_deref().map(str::trim))
            .find(|value| !value.is_empty())
    }

    fn is_callback(&self) -> bool {
        self.state.is_some() || self.code().is_some() || self.status.is_some() ||
            self.error.is_some() || self.error_description.is_some()
    }
}

pub(super) fn routes(config: &Config) -> Router {
    router(Routes {
        auth: TwitchAuth::new(&config.twitch, &config.cloud),
        public_origin: std::env::var("STREAMDING_PUBLIC_URL").ok(),
        port: config.server.restport,
        pending: Default::default(),
    })
}

fn router(routes: Routes) -> Router {
    Router::new()
        .route("/auth/twitch/control", get(control))
        .route("/auth/twitch/message", get(message))
        .route(CALLBACK, get(callback))
        .route(LEGACY, get(legacy))
        .route("/api/connection/auth", get(connection))
        .route(CONNECTION_CALLBACK, get(callback))
        .with_state(routes)
}

async fn control(State(routes): State<Routes>, headers: HeaderMap, Query(params): Query<Params>) -> Response {
    start(&routes, &headers, params, AuthKind::Control, CALLBACK, false)
}

async fn message(State(routes): State<Routes>, headers: HeaderMap, Query(params): Query<Params>) -> Response {
    start(&routes, &headers, params, AuthKind::Message, CALLBACK, false)
}

async fn legacy(State(routes): State<Routes>, headers: HeaderMap, Query(params): Query<Params>) -> Response {
    if params.is_callback() { return finish(&routes, &headers, params, LEGACY).await; }
    let kind = if params.kind.as_deref() == Some("message") { AuthKind::Message } else { AuthKind::Control };
    start(&routes, &headers, params, kind, LEGACY, true)
}

async fn connection(State(routes): State<Routes>, headers: HeaderMap, Query(params): Query<Params>) -> Response {
    if !params.kind.as_deref().is_some_and(|kind| kind.eq_ignore_ascii_case("twitch")) {
        return super::response::respond(StatusCode::BAD_REQUEST, serde_json::json!({
            "error": true, "message": "invalid connection type", "allowed": ["twitch"],
        })).into_response();
    }
    let kind = if params.account.as_deref() == Some("message") || params.auth.as_deref() == Some("message") {
        AuthKind::Message
    } else { AuthKind::Control };
    start(&routes, &headers, params, kind, CONNECTION_CALLBACK, true)
}

async fn callback(State(routes): State<Routes>, headers: HeaderMap, OriginalUri(uri): OriginalUri, Query(params): Query<Params>) -> Response {
    finish(&routes, &headers, params, uri.path()).await
}

fn start(routes: &Routes, headers: &HeaderMap, params: Params, kind: AuthKind, callback: &'static str, legacy: bool) -> Response {
    let Some(origin) = browser_origin(routes, headers) else {
        return failure(StatusCode::BAD_REQUEST, "Open the backend at localhost or its LAN IP address to sign in to Twitch.");
    };
    let browser = browser_cookie(headers).unwrap_or_else(Uuid::new_v4);
    let nonce = Uuid::new_v4();
    let mut callback_url = origin.join(callback).expect("fixed callback path");
    callback_url.query_pairs_mut().append_pair("type", kind.as_str()).append_pair("state", &nonce.to_string());
    let return_to = params.return_to.as_deref().and_then(|value| admin_return(&origin, value))
        .or_else(|| (legacy || params.return_to.is_some()).then(|| DEFAULT_RETURN.to_owned()));
    let Ok(url) = routes.auth.cloud_auth_url(kind, callback_url.as_str()) else {
        return failure(StatusCode::INTERNAL_SERVER_ERROR, "Twitch cloud authorization is unavailable");
    };
    {
        let now = Instant::now();
        let mut pending = routes.pending.lock().unwrap_or_else(|error| error.into_inner());
        pending.retain(|_, flow| flow.expires > now && (flow.browser != browser || flow.kind != kind));
        if pending.len() >= 256 {
            return failure(StatusCode::TOO_MANY_REQUESTS, "Too many pending Twitch authorizations");
        }
        pending.insert(nonce, Pending { browser, kind, callback, return_to, expires: now + SESSION_TTL });
    }
    let secure = if origin.scheme() == "https" { "; Secure" } else { "" };
    let cookie = format!("{SESSION_COOKIE}={browser}; Path=/; Max-Age={}; HttpOnly; SameSite=Lax{secure}", SESSION_TTL.as_secs());
    no_store(([(header::SET_COOKIE, cookie)], Redirect::temporary(&url)).into_response())
}

async fn finish(routes: &Routes, headers: &HeaderMap, params: Params, callback: &str) -> Response {
    let flow = match (params.state, browser_cookie(headers)) {
        (Some(state), Some(browser)) => take_flow(routes, state, browser, callback),
        _ => None,
    };
    let Some(flow) = flow else {
        return failure(StatusCode::BAD_REQUEST, "Twitch authorization expired or was opened in another browser. Start sign-in again.");
    };
    let expected_cloud_account = match flow.kind {
        AuthKind::Control => matches!(params.cloud_auth.as_deref(), None | Some("bot" | "control")),
        AuthKind::Message => matches!(params.cloud_auth.as_deref(), None | Some("message" | "message-bot")),
    };
    if !expected_cloud_account || params.kind.as_deref().is_some_and(|kind| kind != flow.kind.as_str()) ||
        params.status.as_deref().is_some_and(|status| !status.eq_ignore_ascii_case("success")) ||
        params.error.is_some() || params.error_description.is_some()
    {
        return failure(StatusCode::BAD_REQUEST, "Twitch cloud authentication failed");
    }
    let Some(code) = params.code() else {
        return failure(StatusCode::BAD_REQUEST, "Missing cloud Twitch exchange code");
    };
    match routes.auth.exchange_code(flow.kind, code).await {
        Ok(_) => {
            log::success(&format!("Cloud Twitch {} authorization saved", flow.kind.as_str()));
            crate::twitch::authorization_saved();
            crate::integrations::emit_update().await;
            no_store(match flow.return_to {
                Some(path) => Redirect::to(&path).into_response(),
                None => (StatusCode::OK, "Twitch authentication successful. The backend is reconnecting.").into_response(),
            })
        }
        Err(error) => {
            log::warn(&format!("Cloud Twitch exchange failed: {error:#}"));
            failure(StatusCode::BAD_GATEWAY, "Twitch cloud exchange failed")
        }
    }
}

fn take_flow(routes: &Routes, state: Uuid, browser: Uuid, callback: &str) -> Option<Pending> {
    let mut pending = routes.pending.lock().unwrap_or_else(|error| error.into_inner());
    let flow = pending.get(&state)?;
    (flow.expires > Instant::now() && flow.browser == browser && flow.callback == callback)
        .then(|| pending.remove(&state)).flatten()
}

fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
    response.headers_mut().insert(header::REFERRER_POLICY, header::HeaderValue::from_static("no-referrer"));
    response
}

fn failure(status: StatusCode, message: &'static str) -> Response {
    no_store((status, message).into_response())
}

fn browser_cookie(headers: &HeaderMap) -> Option<Uuid> {
    headers.get_all(header::COOKIE).iter().filter_map(|value| value.to_str().ok())
        .flat_map(|cookies| cookies.split(';'))
        .filter_map(|cookie| cookie.trim().split_once('='))
        .find_map(|(name, value)| (name == SESSION_COOKIE).then(|| Uuid::parse_str(value).ok()).flatten())
}

fn browser_origin(routes: &Routes, headers: &HeaderMap) -> Option<Url> {
    if let Some(value) = &routes.public_origin {
        let url = Url::parse(value).ok()?;
        return (matches!(url.scheme(), "http" | "https") && url.host().is_some() &&
            url.username().is_empty() && url.password().is_none()).then_some(url);
    }
    let authority = match headers.get(header::HOST) {
        Some(value) => value.to_str().ok()?.parse::<Authority>().ok()?,
        None => format!("localhost:{}", routes.port).parse::<Authority>().ok()?,
    };
    let url = Url::parse(&format!("http://{authority}/")).ok()?;
    let local = match url.host()? {
        url::Host::Domain(domain) => domain == "localhost",
        url::Host::Ipv4(ip) => ip.is_loopback() || ip.is_private(),
        url::Host::Ipv6(ip) => IpAddr::V6(ip).is_loopback() || ip.is_unique_local(),
    };
    (local && url.username().is_empty() && url.password().is_none()).then_some(url)
}

fn admin_return(origin: &Url, value: &str) -> Option<String> {
    let url = origin.join(value).ok()?;
    if url.origin() != origin.origin() || !url.username().is_empty() || url.password().is_some() ||
        !(url.path() == "/commander" || url.path().starts_with("/commander/")) { return None; }
    Some(url[url::Position::BeforePath..].to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::integrations::{TEST_PATH, TEST_SERIAL};
    use axum::{Json, routing::post};
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    async fn serve(listener: TcpListener, app: Router) {
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    }

    #[tokio::test]
    async fn admin_sign_in_uses_cloud_and_redeems_only_in_the_starting_browser() {
        let _serial = TEST_SERIAL.lock().await;
        let path = std::env::temp_dir().join(format!("streambot-cloud-auth-{}.json", Uuid::new_v4()));
        std::fs::write(&path, r#"{"obs":{"main":{"ip":"localhost"}}}"#).unwrap();
        struct Document(std::path::PathBuf);
        impl Drop for Document {
            fn drop(&mut self) {
                *TEST_PATH.lock().unwrap() = None;
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let _document = Document(path.clone());
        *TEST_PATH.lock().unwrap() = Some(path.clone());

        let exchanges = Arc::new(AtomicUsize::new(0));
        let counter = exchanges.clone();
        let cloud = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cloud_url = format!("http://{}", cloud.local_addr().unwrap());
        serve(cloud, Router::new().route("/api/v1/twitch/exchange", post(move |Json(body): Json<Value>| {
            let counter = counter.clone();
            async move {
                assert_eq!(body, json!({"code": "example-exchange"}));
                counter.fetch_add(1, Ordering::SeqCst);
                Json(json!({"access_token": "example-access", "refresh_token": "example-refresh",
                    "client_id": "cloud-client", "login": "caster", "user_id": "7"}))
            }
        }))).await;

        let config = Config::parse(&format!("[cloud]\nurl: {cloud_url}\n[twitch]\nclient_id: legacy-id\nchannels: [old-channel]\n")).unwrap();
        let local = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = Url::parse(&format!("http://{}", local.local_addr().unwrap())).unwrap();
        let routes = Routes { auth: TwitchAuth::new(&config.twitch, &config.cloud), public_origin: None,
            port: local.local_addr().unwrap().port(), pending: Default::default() };
        serve(local, router(routes)).await;
        let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();

        let mut start = origin.join(LEGACY).unwrap();
        start.query_pairs_mut().append_pair("type", "control")
            .append_pair("returnTo", origin.join("/commander/integrations?tab=twitch#controls").unwrap().as_str());
        let reply = http.get(start).send().await.unwrap();
        assert_eq!(reply.status(), StatusCode::TEMPORARY_REDIRECT);
        let cookie = reply.headers()[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_owned();
        let cloud_start = Url::parse(reply.headers()[header::LOCATION].to_str().unwrap()).unwrap();
        assert_eq!(cloud_start.path(), "/auth/bot");
        let return_url = cloud_start.query_pairs().find(|(key, _)| key == "return_url").unwrap().1;
        let mut callback = Url::parse(&return_url).unwrap();
        assert_eq!(callback.origin(), origin.origin());
        assert_eq!(callback.path(), LEGACY);
        callback.query_pairs_mut().append_pair("cloud_auth", "bot").append_pair("status", "success")
            .append_pair("code", "example-exchange").append_pair("returnTo", "https://example.net/");
        assert_eq!(http.get(callback.clone()).send().await.unwrap().status(), StatusCode::BAD_REQUEST);
        assert_eq!(exchanges.load(Ordering::SeqCst), 0);
        let reply = http.get(callback.clone()).header(header::COOKIE, &cookie).send().await.unwrap();
        assert_eq!(reply.status(), StatusCode::SEE_OTHER);
        assert_eq!(reply.headers()[header::LOCATION], "/commander/integrations?tab=twitch#controls");
        assert_eq!(http.get(callback).header(header::COOKIE, &cookie).send().await.unwrap().status(), StatusCode::BAD_REQUEST);
        assert_eq!(exchanges.load(Ordering::SeqCst), 1);

        let mut auth = TwitchAuth::new(&config.twitch, &config.cloud);
        auth.load().await.unwrap();
        assert_eq!(auth.require_client_id().unwrap(), "cloud-client");
        assert_eq!(auth.token(AuthKind::Control).await.unwrap().unwrap().user_id.as_deref(), Some("7"));
        assert!(auth.token(AuthKind::Message).await.unwrap().is_none());
        let integrations: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(integrations["obs"]["main"]["ip"], "localhost");

        let message = http.get(origin.join("/api/connection/auth?type=twitch&account=message").unwrap()).send().await.unwrap();
        assert_eq!(message.status(), StatusCode::TEMPORARY_REDIRECT);
        let url = Url::parse(message.headers()[header::LOCATION].to_str().unwrap()).unwrap();
        assert_eq!(url.path(), "/auth/message-bot");
        let callback = url.query_pairs().find(|(key, _)| key == "return_url").unwrap().1;
        assert_eq!(Url::parse(&callback).unwrap().path(), CONNECTION_CALLBACK);
    }

    #[test]
    fn only_a_local_admin_path_is_accepted_as_the_return_destination() {
        let origin = Url::parse("http://192.168.1.80:8105").unwrap();
        assert_eq!(admin_return(&origin, "/commander/integrations?tab=audio#twitch").as_deref(),
            Some("/commander/integrations?tab=audio#twitch"));
        for target in ["//example.net/commander", "http://192.168.1.80:9999/commander",
            "/commander/../other", "javascript:void(0)", "/api/auth/twitch"] {
            assert!(admin_return(&origin, target).is_none(), "{target}");
        }
    }
}
