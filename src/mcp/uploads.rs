//! Uploads of MCP clients. A tool call cannot carry a video, so `upload_file` answers a link that
//! takes one file once: `PUT /upload/<id>`. The id is the secret, the client needs no token for it.
use super::{access, activity, tokens};
use crate::{internal::{log, runtime}, media, music};
use anyhow::{anyhow, bail, Result};
use axum::{body::Body, extract::{DefaultBodyLimit, Path as UrlPath}, http::StatusCode, response::{IntoResponse, Response}, routing::put, Json, Router};
use futures_util::StreamExt;
use serde_json::{json, Map, Value};
use std::{collections::HashMap, path::{Path, PathBuf}, sync::{LazyLock, Mutex, MutexGuard}, time::{Duration, Instant}};
use tokio::io::AsyncWriteExt;

const VALID: Duration = Duration::from_secs(10 * 60);
const MAX_OPEN: usize = 100;

struct Ticket { token: String, kind: String, path: String, created: Instant }

static TICKETS: LazyLock<Mutex<HashMap<String, Ticket>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn tickets() -> MutexGuard<'static, HashMap<String, Ticket>> { TICKETS.lock().unwrap_or_else(|error| error.into_inner()) }

/// Prepares the upload of `path` (inside the media or music folder) and answers where to send it.
pub fn prepare(token: &str, kind: &str, path: &str) -> Result<Value, String> {
    if kind == "music" && !music::is_music_file(path) { return Err("this is not a music file the player supports".into()); }
    let id = uuid::Uuid::new_v4().simple().to_string();
    let mut tickets = tickets();
    tickets.retain(|_, ticket| ticket.created.elapsed() < VALID);
    if tickets.len() >= MAX_OPEN { return Err("too many open uploads, use the links you have first".into()); }
    tickets.insert(id.clone(), Ticket { token: token.to_owned(), kind: kind.to_owned(), path: path.to_owned(), created: Instant::now() });
    Ok(json!({"upload_path": format!("/upload/{id}"), "method": "PUT", "expires_in_seconds": VALID.as_secs()}))
}

/// Ends the upload in every case, also when the client disconnects and the request is dropped.
struct Running { activity: u64, file: PathBuf, result: Result<Value, String> }

impl Drop for Running {
    fn drop(&mut self) {
        activity::finish(self.activity, &self.result);
        // After a stored upload there is nothing left at this path.
        let _ = std::fs::remove_file(&self.file);
    }
}

async fn save(body: Body, file: &Path, limit: u64) -> Result<()> {
    if let Some(folder) = file.parent() { tokio::fs::create_dir_all(folder).await?; }
    let mut out = tokio::fs::File::create(file).await?;
    let (mut body, mut size) = (body.into_data_stream(), 0u64);
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        size += chunk.len() as u64;
        if size > limit { bail!("file too large"); }
        out.write_all(&chunk).await?;
    }
    if size == 0 { bail!("the file is empty"); }
    out.flush().await?;
    Ok(())
}

async fn receive(ticket: Ticket, body: Body) -> Result<Value, String> {
    let arguments = Map::from_iter([("kind".to_owned(), json!(ticket.kind)), ("path".to_owned(), json!(ticket.path))]);
    let music = ticket.kind == "music";
    let (folder, limit) = if music { music::api::upload_folder() } else { media::upload_folder() };
    log::regular(&format!("mcp: {} uploads {} {:?}", ticket.token, ticket.kind, ticket.path));
    let mut running = Running {
        activity: activity::begin(&ticket.token, "upload_file", true, &arguments),
        file: folder.join(uuid::Uuid::new_v4().to_string()),
        result: Err("the upload was interrupted".into()),
    };
    if let Err(error) = save(body, &running.file, limit).await {
        running.result = Err(error.to_string());
        return running.result.clone();
    }
    // Storing goes on when the client disconnects.
    let stored = runtime::spawn(async move {
        running.result = if music { music::api::add_upload(&ticket.path, &running.file).await }
            else { media::add_upload(&ticket.path, &running.file).await.map(|path| json!({"path": path})).map_err(|error| error.to_string()) };
        running.result.clone()
    });
    stored.await.map_err(|error| anyhow!(error).to_string())?
}

async fn upload(UrlPath(id): UrlPath<String>, body: Body) -> Response {
    let refuse = |status: StatusCode, message: &str| (status, Json(json!({"error": message}))).into_response();
    let Some(ticket) = tickets().remove(&id).filter(|ticket| ticket.created.elapsed() < VALID) else {
        return refuse(StatusCode::NOT_FOUND, "this upload link was used or has expired, ask upload_file for a new one");
    };
    // The token can have been revoked or limited since.
    if !tokens::profile_of(&ticket.token).await.is_ok_and(|profile| profile >= Some(access::file_changes(&ticket.kind))) {
        return refuse(StatusCode::FORBIDDEN, "the profile of this token does not allow uploads");
    }
    match receive(ticket, body).await {
        Ok(result) => Json(result).into_response(),
        Err(error) => refuse(StatusCode::BAD_REQUEST, &error),
    }
}

pub fn routes() -> Router { Router::new().route("/upload/{id}", put(upload).layer(DefaultBodyLimit::disable())) }

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_link_belongs_to_one_file_and_ends() {
        assert!(prepare("t", "music", "a.txt").is_err());
        let link = prepare("t", "media", "a/b.png").unwrap()["upload_path"].as_str().unwrap().to_owned();
        let id = link.strip_prefix("/upload/").unwrap().to_owned();
        assert_eq!(tickets().get(&id).map(|ticket| (ticket.kind.clone(), ticket.path.clone())), Some(("media".into(), "a/b.png".into())));
        if let (Some(ticket), Some(past)) = (tickets().get_mut(&id), Instant::now().checked_sub(VALID)) { ticket.created = past; }
        assert_eq!(upload(UrlPath(id.clone()), Body::from("x")).await.status(), StatusCode::NOT_FOUND, "expired");
        assert!(!tickets().contains_key(&id));
    }

    #[tokio::test]
    async fn files_are_limited_and_not_empty() {
        let file = std::env::temp_dir().join(format!("streambot-mcp-upload-{}", uuid::Uuid::new_v4()));
        assert!(save(Body::from("12345"), &file, 4).await.is_err() && save(Body::empty(), &file, 4).await.is_err());
        save(Body::from("1234"), &file, 4).await.unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"1234");
        std::fs::remove_file(&file).unwrap();
    }
}
