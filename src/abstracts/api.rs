//! One API definition for both REST and JSON-RPC WebSocket requests.
use std::{future::Future, pin::Pin};
use serde_json::{json, Value};

pub type ApiFuture<'a> = Pin<Box<dyn Future<Output = Value> + Send + 'a>>;

/// A file uploaded through a multipart/form-data REST POST.
/// `data` contains the binary bytes; filenames are never used as filesystem paths.
#[derive(Debug, Clone)]
pub struct UploadedFile {
    pub field_name: String,
    pub file_name: Option<String>,
    pub content_type: Option<String>,
    pub data: Vec<u8>,
}

/// Mirrors the endpoint settings of the TypeScript BaseApi.
/// The REST and WebSocket servers own connections and routing.
pub trait Api: Send + Sync + 'static {
    fn rest_endpoint(&self) -> Option<&str> { None }
    fn rest_post(&self) -> bool { false }
    fn websocket_method(&self) -> Option<&str> { None }

    /// Whether REST answers with the bare result instead of `{data, status}` (TS APIs that call
    /// `res.json` themselves, like `overlay/fonts/upload`). The status code follows `error` as usual.
    fn raw_response(&self) -> bool { false }

    /// Shared JSON handler for REST and WebSocket.
    fn handle(&self, data: Value) -> ApiFuture<'_>;

    /// Override on APIs that accept multipart file uploads. `data` holds the
    /// other multipart form fields, and `files` holds actual file bytes.
    /// Normal JSON POSTs continue to use `handle`.
    fn handle_upload(&self, _data: Value, _files: Vec<UploadedFile>) -> ApiFuture<'_> {
        Box::pin(async { json!({"error": "This API does not support file uploads"}) })
    }
}

/// Closure-backed API for the common case of a thin wrapper around a helper.
///
/// ```ignore
/// register(FnApi::post("variables/set", "variables_set", |data| async move { ... }))
/// ```
pub struct FnApi<F> {
    rest: Option<&'static str>,
    post: bool,
    websocket: Option<&'static str>,
    handler: F,
}

impl<F, Fut> FnApi<F>
where
    F: Fn(Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Value> + Send + 'static,
{
    /// REST POST endpoint plus WebSocket method (the most common TS combination).
    pub fn post(rest: &'static str, websocket: &'static str, handler: F) -> Self {
        Self { rest: Some(rest), post: true, websocket: Some(websocket), handler }
    }

    /// REST GET endpoint plus WebSocket method.
    pub fn get(rest: &'static str, websocket: &'static str, handler: F) -> Self {
        Self { rest: Some(rest), post: false, websocket: Some(websocket), handler }
    }

    /// WebSocket-only method.
    pub fn websocket(websocket: &'static str, handler: F) -> Self {
        Self { rest: None, post: false, websocket: Some(websocket), handler }
    }

    /// Any combination, for the few APIs that do not fit the shortcuts above.
    pub fn new(rest: Option<&'static str>, post: bool, websocket: Option<&'static str>, handler: F) -> Self {
        Self { rest, post, websocket, handler }
    }
}

impl<F, Fut> Api for FnApi<F>
where
    F: Fn(Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Value> + Send + 'static,
{
    fn rest_endpoint(&self) -> Option<&str> { self.rest }
    fn rest_post(&self) -> bool { self.post }
    fn websocket_method(&self) -> Option<&str> { self.websocket }
    fn handle(&self, data: Value) -> ApiFuture<'_> { Box::pin((self.handler)(data)) }
}

/// `{"error": message}` — the error shape every TS API returned.
pub fn api_error(message: impl std::fmt::Display) -> Value {
    json!({"error": message.to_string()})
}

/// Converts a helper result into the API response shape.
pub fn api_result(result: anyhow::Result<Value>) -> Value {
    result.unwrap_or_else(api_error)
}
