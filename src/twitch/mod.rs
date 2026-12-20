pub mod access;
pub mod auth;
pub mod channel_points;
pub mod clip_media;
pub mod clips;
pub mod client;
pub mod commands;
pub mod community_gifts;
pub mod events;
pub mod eventsub;
pub use client::TwitchClient;
pub mod data;
pub mod macro_task;
pub mod message_links;
pub mod moderation;
pub mod permissions;
pub mod shield;
pub mod sub_months;
pub mod user_list;
pub mod users;

use std::sync::{Arc, RwLock};

static CLIENT: RwLock<Option<Arc<TwitchClient>>> = RwLock::new(None);

/// The connected Twitch client (TS `getTwitchClient()`); `None` until connected.
pub fn client() -> Option<Arc<TwitchClient>> {
    CLIENT.read().unwrap_or_else(|e| e.into_inner()).clone()
}

fn set_client(client: Option<Arc<TwitchClient>>) {
    *CLIENT.write().unwrap_or_else(|e| e.into_inner()) = client;
}


use std::{io, thread};
use tokio::sync::{mpsc, oneshot};

pub struct TwitchService {
    stop: Option<oneshot::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
    exits: mpsc::UnboundedReceiver<io::Result<()>>,
}

/// REST/WebSocket APIs and macro channels of this domain; called with the other `register_apis`.
pub fn register_apis() -> Result<(), String> {
    commands::api::register_task();
    commands::api::register_apis()?;
    shield::register_apis()?;
    macro_task::register_task();
    channel_points::api::register_task();
    channel_points::api::register_apis()?;
    moderation::register_apis()
}

pub fn init(config: &crate::config::Config) -> io::Result<TwitchService> {
    data::init();
    shield::init();
    user_list::init();
    let twitch_config = config.twitch.clone();
    let cloud_config = config.cloud.clone();
    let (stop, stop_rx) = oneshot::channel();
    let (exit_tx, exits) = mpsc::unbounded_channel();
    let thread = thread::Builder::new().name("streambot-twitch".into()).spawn(move || {
        let result = run_worker(twitch_config, cloud_config, stop_rx);
        let _ = exit_tx.send(result);
    })?;
    Ok(TwitchService { stop: Some(stop), thread: Some(thread), exits })
}

/// The Twitch connection for the panels: the Rust-only `notify_twitch_connection` and the shared
/// `notify_connection_update` of the connection list (TS `setManagedConnection("twitch")`).
fn publish_connection(state: serde_json::Value) {
    crate::server::registry::notify("notify_twitch_connection", state.clone());
    crate::connection::set("twitch", serde_json::json!({"enabled": true, "state": state["state"], "connected": state["connected"], "message": state.get("message").cloned().unwrap_or_else(|| state["state"].clone())}));
}

fn run_worker(twitch: crate::config::TwitchConfig, cloud: crate::config::CloudConfig,
              mut stop: oneshot::Receiver<()>) -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    runtime.block_on(async move {
        publish_connection(serde_json::json!({"state":"connecting","connected":false}));
        let client = tokio::select! {
            result = TwitchClient::connect(&twitch, &cloud) => match result {
                Ok(Some(client)) => {
                    let client = Arc::new(client);
                    set_client(Some(client.clone()));
                    publish_connection(serde_json::json!({"state":"connected","connected":true}));
                    Some(client)
                }
                Ok(None) => {
                    publish_connection(serde_json::json!({"state":"auth_required","connected":false}));
                    None
                }
                Err(error) => {
                    crate::internal::log::warn(&format!("Twitch initialization failed: {error:#}"));
                    publish_connection(serde_json::json!({"state":"error","connected":false,"message":error.to_string()}));
                    None
                }
            },
            _ = &mut stop => return Ok(()),
        };
        match &client {
            Some(client) => events::run(client, stop).await,
            None => { let _ = stop.await; }
        }
        set_client(None);
        publish_connection(serde_json::json!({"state":"disconnected","connected":false}));
        Ok(())
    })
}

impl TwitchService {
    pub async fn wait_for_exit(&mut self) -> Option<io::Result<()>> { self.exits.recv().await }
    pub async fn shutdown(&mut self) -> io::Result<()> {
        if let Some(tx) = self.stop.take() { let _ = tx.send(()); }
        if let Some(thread) = self.thread.take() {
            tokio::task::spawn_blocking(move || thread.join().map_err(|_| io::Error::other("Twitch thread panicked")))
                .await.map_err(io::Error::other)??;
        }
        Ok(())
    }
}
