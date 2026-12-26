//! MCP server (Model Context Protocol, Streamable HTTP) for AI clients: `http://<host>:8110/mcp`.
//! It has its own thread, runtime and port. Every request needs a token (`tokens`), whose profile
//! decides which tools (`tools`) it can use.
mod access;
mod activity;
mod events;
mod tokens;
mod tools;
mod uploads;

use crate::{abstracts::api::{api_error, FnApi}, internal::log, server::{self, apis::register}};
use axum::{extract::Request, http::{header, request::Parts, StatusCode}, middleware::Next, response::{IntoResponse, Response}, Router};
use rmcp::{model::{CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig},
    service::RequestContext, transport::streamable_http_server::{session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService}, ErrorData, RoleServer, ServerHandler};
use serde_json::{json, Value};
use std::{io, net::SocketAddr, sync::{atomic::{AtomicBool, Ordering}, Arc}, thread};
use tokio::sync::oneshot;

const MAX_BODY: usize = 4 * 1024 * 1024;
const INSTRUCTIONS: &str = "Controls a Twitch streaming bot. Macros are YAML files with a list of tasks; events, chat commands, channel point rewards and auto macros run them. What happens on an event (follow, raid, OBS scene, ...) is set with list_events, get_event and save_event. Buttons, pickers and other controls the user wants on the dashboard are dashboard cards: list_dashboard_cards and save_dashboard_card. \
    Read a few existing files with list_files and read_file before writing one, and follow their format. Images, videos and sounds are the kind media: send them with upload_file, never to other addresses of the bot. Changes are live at once, possibly while the owner is streaming.";

static RUNNING: AtomicBool = AtomicBool::new(false);

#[derive(Clone)]
struct Handler;

fn token_of(context: &RequestContext<RoleServer>) -> Result<tokens::Token, ErrorData> {
    context.extensions.get::<Parts>().and_then(|parts| parts.extensions.get::<tokens::Token>()).cloned().ok_or_else(|| ErrorData::invalid_request("not authenticated", None))
}

impl ServerHandler for Handler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("streambot", crate::VERSION)).with_instructions(INSTRUCTIONS)
    }

    async fn list_tools(&self, _request: Option<PaginatedRequestParams>, context: RequestContext<RoleServer>) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(tools::available(token_of(&context)?.profile)))
    }

    async fn call_tool(&self, request: CallToolRequestParams, context: RequestContext<RoleServer>) -> Result<CallToolResponse, ErrorData> {
        let token = token_of(&context)?;
        Ok(match tools::call(&token.name, token.profile, &request.name, request.arguments.unwrap_or_default()).await {
            Ok(mut result) => {
                // The bot does not know under which name the client reaches it.
                let host = context.extensions.get::<Parts>().and_then(|parts| parts.headers.get(header::HOST)).and_then(|host| host.to_str().ok());
                if let (Some(path), Some(host)) = (result["upload_path"].as_str(), host) { result["command"] = json!(format!("curl -T <local file> http://{host}{path}")); }
                CallToolResult::success(vec![ContentBlock::text(result.to_string())])
            }
            Err(error) => CallToolResult::error(vec![ContentBlock::text(error)]),
        }.into())
    }
}

/// Lets a request through when it carries a valid token, and hands the token to the handler.
async fn authenticate(mut request: Request, next: Next) -> Response {
    let secret = request.headers().get(header::AUTHORIZATION).and_then(|value| value.to_str().ok()).and_then(|value| value.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer")).map(|(_, secret)| secret.trim().to_owned());
    let token = match secret {
        Some(secret) => tokens::verify(&secret).await,
        None => Ok(None),
    };
    match token {
        Ok(Some(token)) => { request.extensions_mut().insert(token); next.run(request).await }
        Ok(None) => (StatusCode::UNAUTHORIZED, [(header::WWW_AUTHENTICATE, "Bearer")], "a valid access token is required").into_response(),
        Err(error) => {
            log::error(&format!("mcp tokens cannot be read: {error:#}"));
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

fn router() -> Router {
    // Clients reach the bot under any name of the host. That is safe without a list of host names:
    // the token protects against DNS rebinding, and browser pages are refused by their origin.
    let config = StreamableHttpServerConfig::default().with_legacy_session_mode(false).with_json_response(true)
        .with_max_request_body_bytes(MAX_BODY).disable_allowed_hosts().enforce_origin_validation();
    let service = StreamableHttpService::new(|| Ok(Handler), Arc::new(LocalSessionManager::default()), config);
    Router::new().route_service("/mcp", service).layer(axum::middleware::from_fn(authenticate)).merge(uploads::routes())
}

async fn serve(port: u16) -> io::Result<()> {
    let address = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = tokio::net::TcpListener::bind(address).await?;
    RUNNING.store(true, Ordering::Relaxed);
    log::success(&format!("MCP server listening on http://{address}/mcp"));
    axum::serve(listener, router()).await
}

pub struct McpService { stop: oneshot::Sender<()>, thread: thread::JoinHandle<()> }

/// Starts the server unless its port is 0. The bot runs on without it when it fails.
pub fn start(port: u16) -> Option<McpService> {
    if port == 0 { return None; }
    let (stop, stopped) = oneshot::channel();
    let spawned = thread::Builder::new().name("sbbe-mcp-l".into()).spawn(move || {
        if let Err(error) = server::run_server("mcp", serve(port), stopped) { log::error(&format!("MCP server failed: {error}")); }
        RUNNING.store(false, Ordering::Relaxed);
    });
    match spawned {
        Ok(thread) => Some(McpService { stop, thread }),
        Err(error) => { log::error(&format!("MCP server failed: {error}")); None }
    }
}

impl McpService {
    pub async fn shutdown(self) {
        let _ = self.stop.send(());
        if !matches!(tokio::task::spawn_blocking(move || self.thread.join()).await, Ok(Ok(()))) { log::warn("MCP server thread panicked"); }
    }
}

const INVALID_PROFILE: &str = "profile must be read_only, standard or full_access";

/// Token management for the admin panel.
pub fn register_apis() -> Result<(), String> {
    register(FnApi::get("mcp/tokens", "mcp_tokens", |_| async {
        let port = crate::config::try_get().map(|config| config.server.mcpport);
        match tokens::list().await { Ok(tokens) => json!({"running": RUNNING.load(Ordering::Relaxed), "port": port, "tokens": tokens}), Err(error) => api_error(error) }
    }))?;
    register(FnApi::post("mcp/tokens/create", "mcp_token_create", |data| async move {
        let Ok(profile) = serde_json::from_value(data["profile"].clone()) else { return api_error(INVALID_PROFILE) };
        let name = data["name"].as_str().unwrap_or_default();
        match tokens::create(name, profile).await {
            Ok(secret) => { log::notice(&format!("mcp token {:?} created", name.trim())); json!({"token": secret}) }
            Err(error) => api_error(error),
        }
    }))?;
    register(FnApi::post("mcp/tokens/profile", "mcp_token_profile", |data| async move {
        let Ok(profile) = serde_json::from_value(data["profile"].clone()) else { return api_error(INVALID_PROFILE) };
        match tokens::set_profile(data["id"].as_str().unwrap_or_default(), profile).await {
            Ok(()) => { log::notice(&format!("mcp token profile changed to {profile:?}")); Value::Null }
            Err(error) => api_error(error),
        }
    }))?;
    register(FnApi::post("mcp/tokens/revoke", "mcp_token_revoke", |data| async move {
        match tokens::revoke(data["id"].as_str().unwrap_or_default()).await { Ok(()) => { log::notice("mcp token revoked"); Value::Null } Err(error) => api_error(error) }
    }))
}

#[cfg(test)]
mod tests {
    use super::{*, tokens::Profile};
    use crate::config::integrations::{TEST_PATH, TEST_SERIAL};

    #[tokio::test]
    async fn requests_need_a_valid_token_and_get_the_tools_of_its_profile() {
        let _serial = TEST_SERIAL.lock().await;
        let path = std::env::temp_dir().join(format!("streambot-mcp-test-{}.json", uuid::Uuid::new_v4()));
        std::fs::write(&path, r#"{"obs": {"keep": true}, "mcp": {"tokens": [{"id": "x", "name": "x", "profile": "admin", "hash": "", "created_at": ""}]}}"#).unwrap();
        *TEST_PATH.lock().unwrap() = Some(path.clone());

        let read = tokens::create(" reader ", Profile::ReadOnly).await.unwrap();
        let full = tokens::create("full", Profile::FullAccess).await.unwrap();
        assert!(tokens::create("reader", Profile::FullAccess).await.is_err(), "names are unique");
        assert!(tokens::create(" ", Profile::ReadOnly).await.is_err() && tokens::create("a\nb", Profile::ReadOnly).await.is_err());
        let stored = std::fs::read_to_string(&path).unwrap();
        assert!(!stored.contains(&read) && stored.contains("keep"), "only the hash is stored, other sections stay");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let served = tokio::spawn(async move { axum::serve(listener, router()).await });
        let client = reqwest::Client::new();
        let post = |authorization: Option<String>, method: &str, params: Value| {
            let mut request = client.post(&url).header("Accept", "application/json, text/event-stream").json(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}));
            if let Some(value) = authorization { request = request.header("Authorization", value); }
            request
        };
        let bearer = |secret: &str| Some(format!("Bearer {secret}"));

        for authorization in [None, bearer("sbmcp_wrong"), bearer(""), Some(read.clone()), Some(format!("Basic {read}"))] {
            let response = post(authorization.clone(), "tools/list", json!({})).send().await.unwrap();
            assert_eq!((response.status().as_u16(), response.headers()["www-authenticate"].to_str().unwrap()), (401, "Bearer"), "{authorization:?}");
        }
        assert_eq!(post(bearer(&read), "tools/list", json!({})).header("Origin", "http://evil.example").send().await.unwrap().status(), 403);

        let hello = json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}});
        let answer: Value = post(bearer(&read), "initialize", hello).send().await.unwrap().json().await.unwrap();
        assert_eq!((&answer["result"]["serverInfo"]["name"], &answer["result"]["protocolVersion"]), (&json!("streambot"), &json!("2025-06-18")));

        let count = async |secret: &str| post(bearer(secret), "tools/list", json!({})).send().await.unwrap().json::<Value>().await.unwrap()["result"]["tools"].as_array().unwrap().len();
        assert_eq!(count(&read).await, tools::available(Profile::ReadOnly).len());
        assert_eq!(count(&full).await, tools::available(Profile::FullAccess).len());
        let refused: Value = post(bearer(&read), "tools/call", json!({"name": "run_macro", "arguments": {"macro": "a"}})).send().await.unwrap().json().await.unwrap();
        assert_eq!(refused["result"]["isError"], true, "{refused}");

        let listed = tokens::list().await.unwrap();
        assert_eq!(listed.len(), 2, "a token with an unknown profile grants nothing");
        assert!(listed[0]["last_used"].is_string() && listed[0].get("hash").is_none());
        let id = listed[0]["id"].as_str().unwrap();
        tokens::set_profile(id, Profile::Standard).await.unwrap();
        assert_eq!(count(&read).await, tools::available(Profile::Standard).len(), "the same token gets the new profile at once");
        tokens::set_profile(id, Profile::ReadOnly).await.unwrap();
        assert_eq!(count(&read).await, tools::available(Profile::ReadOnly).len());
        assert!(tokens::set_profile("nope", Profile::FullAccess).await.is_err() && tokens::set_profile("x", Profile::ReadOnly).await.is_ok());
        assert!(std::fs::read_to_string(&path).unwrap().contains("keep"));
        tokens::revoke(listed[0]["id"].as_str().unwrap()).await.unwrap();
        assert!(tokens::revoke("nope").await.is_err());
        assert_eq!(post(bearer(&read), "tools/list", json!({})).send().await.unwrap().status(), 401, "revoked at once");
        assert_eq!(count(&full).await, tools::available(Profile::FullAccess).len());

        served.abort();
        *TEST_PATH.lock().unwrap() = None;
        std::fs::remove_file(&path).unwrap();
    }
}
