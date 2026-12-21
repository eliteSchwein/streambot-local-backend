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

use std::sync::{Arc, LazyLock, RwLock};

static CLIENT: RwLock<Option<Arc<TwitchClient>>> = RwLock::new(None);

/// The connected Twitch client (TS `getTwitchClient()`); `None` until connected.
pub fn client() -> Option<Arc<TwitchClient>> {
    CLIENT.read().unwrap_or_else(|e| e.into_inner()).clone()
}

fn set_client(client: Option<Arc<TwitchClient>>) {
    *CLIENT.write().unwrap_or_else(|e| e.into_inner()) = client;
}


use std::{future::Future, io, thread, time::Duration};
use tokio::sync::{mpsc, oneshot, watch};

static AUTHORIZATION: LazyLock<watch::Sender<()>> = LazyLock::new(|| watch::channel(()).0);

pub fn authorization_saved() { AUTHORIZATION.send_replace(()); }

fn is_current(expected: &TwitchClient) -> bool {
    client().is_some_and(|active| std::ptr::eq(active.as_ref(), expected))
}

// Match the TS startup backoff, then keep retrying at the final interval.
const CONNECT_RETRY_DELAYS: [Duration; 5] = [
    Duration::from_secs(5), Duration::from_secs(10), Duration::from_secs(20),
    Duration::from_secs(30), Duration::from_secs(60),
];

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
    users::register_apis()?;
    moderation::register_apis()
}

pub fn init(config: &crate::config::Config) -> io::Result<TwitchService> {
    data::init();
    shield::init();
    user_list::init();
    let twitch_config = config.twitch.clone();
    let cloud_config = config.cloud.clone();
    let authorization = AUTHORIZATION.subscribe();
    let (stop, stop_rx) = oneshot::channel();
    let (exit_tx, exits) = mpsc::unbounded_channel();
    let thread = thread::Builder::new().name("sbbe-twitch-s".into()).spawn(move || {
        let result = run_worker(twitch_config, cloud_config, stop_rx, authorization);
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
              mut stop: oneshot::Receiver<()>, mut authorization: watch::Receiver<()>) -> io::Result<()> {
    let runtime = crate::internal::runtime::network_pool("twitch")?;
    runtime.block_on(async move {
        loop {
            publish_connection(serde_json::json!({"state":"connecting","connected":false}));
            let session = async {
                let client = Arc::new(connect_with_retry(
                    || TwitchClient::connect(&twitch, &cloud), CONNECT_RETRY_DELAYS,
                ).await);
                set_client(Some(client.clone()));
                publish_connection(serde_json::json!({"state":"connected","connected":true}));
                events::run(client).await;
            };
            let reconnect = tokio::select! {
                biased;
                _ = &mut stop => false,
                changed = authorization.changed() => changed.is_ok(),
                _ = session => false,
            };
            set_client(None);
            if !reconnect { break; }
            data::clear();
            user_list::clear();
            clips::clear_streamer();
            channel_points::clear_runtime();
        }
        publish_connection(serde_json::json!({"state":"disconnected","connected":false}));
        Ok(())
    })
}

async fn connect_with_retry<T, F: Future<Output = anyhow::Result<Option<T>>>>(
    mut connect: impl FnMut() -> F, delays: [Duration; 5],
) -> T {
    let mut attempt = 0;
    loop {
        let delay = match connect().await {
            Ok(Some(client)) => return client,
            Ok(None) => {
                publish_connection(serde_json::json!({"state":"auth_required","connected":false}));
                // With no credentials, check periodically for a saved control token.
                delays[delays.len() - 1]
            }
            Err(error) => {
                let delay = delays[attempt];
                attempt = (attempt + 1).min(delays.len() - 1);
                let message = format!("Twitch initialization failed: {error:#}. Retrying in {}s", delay.as_secs());
                crate::internal::log::warn(&message);
                publish_connection(serde_json::json!({"state":"connecting","connected":false,"message":message}));
                delay
            }
        };
        tokio::time::sleep(delay).await;
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, future};

    #[tokio::test]
    async fn startup_retries_until_credentials_and_connection_are_ready() {
        let attempts = Cell::new(0);
        let connected = connect_with_retry(
            || {
                let attempt = attempts.get();
                attempts.set(attempt + 1);
                future::ready(match attempt {
                    0 => Ok(None),
                    1..=6 => Err(anyhow::anyhow!("temporarily unavailable")),
                    _ => Ok(Some("connected")),
                })
            },
            [Duration::ZERO; 5],
        ).await;
        assert_eq!(connected, "connected");
        assert_eq!(attempts.get(), 8);
    }

    #[tokio::test]
    async fn saved_authorization_interrupts_the_retry_delay() {
        let (saved, mut authorization) = watch::channel(());
        let (attempted, attempt) = oneshot::channel();
        let mut attempted = Some(attempted);
        let connecting = connect_with_retry(
            || {
                attempted.take().expect("unexpected second attempt").send(()).unwrap();
                future::ready(Err::<Option<()>, _>(anyhow::anyhow!("temporarily unavailable")))
            },
            CONNECT_RETRY_DELAYS,
        );
        let save_after_attempt = async {
            attempt.await.unwrap();
            saved.send_replace(());
        };
        let (reconnect, ()) = tokio::time::timeout(
            Duration::from_secs(2),
            async {
                tokio::join!(async {
                    tokio::select! {
                        changed = authorization.changed() => changed.is_ok(),
                        _ = connecting => false,
                    }
                }, save_after_attempt)
            },
        ).await.expect("saving auth should interrupt the wait");
        assert!(reconnect);
    }
}
