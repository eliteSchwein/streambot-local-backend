//! Pairs bots of the same streamer on the local network without a code: they exchange their addresses and a public key
//! through the cloud, which is how they already trust each other. The cloud passes the public keys on but cannot
//! calculate the key they agree on. After that it is a normal pairing (`lan`).
use super::{lan::{is_local, Code, Key}, own_identity, state, NODE};
use crate::{cloud, internal::{log, runtime}};
use anyhow::{anyhow, Context, Result};
use aws_lc_rs::{agreement::{agree_ephemeral, EphemeralPrivateKey, UnparsedPublicKey, X25519}, rand::SystemRandom};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, net::Ipv4Addr, sync::{LazyLock, Mutex, MutexGuard}, time::{Duration, Instant}};

/// Sent as an event: every version of the cloud passes it on, and a bot that does not know it ignores it.
pub const EVENT: &str = "event_bot2bot_link";
/// The other bot may still be starting when the cloud lists it.
const START_DELAY: Duration = Duration::from_secs(3);
const ANSWER_WITHIN: Duration = Duration::from_secs(20);

/// The half of a key agreement that never leaves this bot.
pub struct Half { private: EphemeralPrivateKey, public: Vec<u8> }

impl Half {
    pub fn new() -> Result<Self> {
        let failed = |_| anyhow!("no key could be created");
        let private = EphemeralPrivateKey::generate(&X25519, &SystemRandom::new()).map_err(failed)?;
        let public = private.compute_public_key().map_err(failed)?.as_ref().to_vec();
        Ok(Self { private, public })
    }

    /// The same key on both sides. The offering side comes first in it.
    pub fn agree(self, other: &[u8], offering: bool) -> Result<Key> {
        let (first, second) = if offering { (self.public.as_slice(), other) } else { (other, self.public.as_slice()) };
        let parts = [first, second].concat();
        agree_ephemeral(self.private, UnparsedPublicKey::new(&X25519, other), anyhow!("the key of the other bot is invalid"), |secret| Ok(Sha256::new().chain_update(b"streambot-link").chain_update(secret).chain_update(&parts).finalize().into()))
    }
}

struct Waiting { half: Half, since: Instant }

/// The bots that got an offer, by their id in the cloud.
static WAITING: LazyLock<Mutex<HashMap<String, Waiting>>> = LazyLock::new(Default::default);

fn waiting() -> MutexGuard<'static, HashMap<String, Waiting>> { WAITING.lock().unwrap_or_else(|error| error.into_inner()) }

fn own_addresses() -> Vec<Ipv4Addr> { crate::yolobox::network::interfaces().into_iter().map(|(address, _)| address).filter(|address| is_local(*address)).collect() }

async fn send(to: &str, step: &str, public: &[u8]) -> Result<()> {
    let payload = json!({"event": EVENT, "step": step, "key": URL_SAFE_NO_PAD.encode(public), "id": NODE.own_id(), "addresses": own_addresses(), "port": own_identity().await.port});
    let message = json!({"type": "bot2bot_send", "id": uuid::Uuid::new_v4().to_string(), "to": [to], "kind": "event", "name": EVENT, "hops": 0, "payload": payload});
    if cloud::send_raw(message) { Ok(()) } else { Err(anyhow!("the cloud is not connected")) }
}

/// What the panel shows about the search for a bot; `None` when it is over.
fn tell(id: &str, searching: bool, problem: &str) {
    let mut state = state();
    state.searches.insert(id.to_owned(), json!({"searching": searching, "problem": problem}));
    super::notify(&state);
}

/// Bots that just came online in the cloud. Only one of two bots offers, so they do not pair twice at once.
pub fn came_online(ids: Vec<String>) {
    if ids.is_empty() { return; }
    runtime::spawn(async move {
        tokio::time::sleep(START_DELAY).await;
        let own = own_identity().await.cloud_id;
        for id in ids {
            if own.is_empty() || own >= id || NODE.has_declined(&id) || !NODE.needs_pairing(&id) { continue; }
            search(&id).await;
        }
    });
}

/// Looks for a bot of the cloud on the local network.
pub async fn search(id: &str) {
    tell(id, true, "");
    let offered = async {
        let half = Half::new()?;
        let (public, since) = (half.public.clone(), Instant::now());
        waiting().insert(id.to_owned(), Waiting { half, since });
        send(id, "offer", &public).await?;
        Ok::<_, anyhow::Error>(since)
    }.await;
    let since = match offered { Ok(since) => since, Err(error) => { tell(id, false, &format!("{error:#}")); return; } };
    let id = id.to_owned();
    runtime::spawn(async move {
        tokio::time::sleep(ANSWER_WITHIN).await;
        if waiting().remove_if(&id, |waiting| waiting.since == since) { tell(&id, false, "it does not answer: it needs an update, or it was disconnected there on purpose"); }
    });
}

trait RemoveIf { fn remove_if(&mut self, id: &str, condition: impl FnOnce(&Waiting) -> bool) -> bool; }
impl RemoveIf for HashMap<String, Waiting> {
    fn remove_if(&mut self, id: &str, condition: impl FnOnce(&Waiting) -> bool) -> bool { self.get(id).is_some_and(condition) && self.remove(id).is_some() }
}

/// Whether a message of the cloud belongs to this. Then it is not run as an event.
pub fn take(message: &Value) -> bool {
    if message["kind"] != "event" || message["payload"]["event"] != EVENT { return false; }
    let message = message.clone();
    runtime::spawn(async move {
        let id = message["from"]["instance_id"].as_str().unwrap_or_default().to_owned();
        let name = message["from"]["name"].as_str().unwrap_or_default().to_owned();
        let payload = &message["payload"];
        let result = match payload["step"].as_str() { Some("offer") => offered(&id, payload).await, Some("answer") => answered(&id, payload).await, _ => Ok(()) };
        if let Err(error) = result {
            log::regular(&format!("bot2bot: {name} is not linked on the local network: {error:#}"));
            tell(&id, false, &format!("{error:#}"));
        }
    });
    true
}

fn public_key(payload: &Value) -> Result<Vec<u8>> { payload["key"].as_str().and_then(|key| URL_SAFE_NO_PAD.decode(key).ok()).context("the other bot sent no key") }

async fn offered(id: &str, payload: &Value) -> Result<()> {
    if id.is_empty() || NODE.has_declined(id) || !NODE.needs_pairing(id) { return Ok(()); }
    // Both offered at the same time: the one that offers by itself goes on.
    if own_identity().await.cloud_id.as_str() < id && waiting().contains_key(id) { return Ok(()); }
    waiting().remove(id);
    let other = public_key(payload)?;
    let half = Half::new()?;
    let public = half.public.clone();
    NODE.expect(half.agree(&other, false)?);
    send(id, "answer", &public).await
}

async fn answered(id: &str, payload: &Value) -> Result<()> {
    // Only an answer to an own offer counts.
    let Some(waiting) = waiting().remove(id) else { return Ok(()) };
    let key = waiting.half.agree(&public_key(payload)?, true)?;
    let addresses = payload["addresses"].as_array().into_iter().flatten().filter_map(|address| address.as_str()?.parse().ok()).collect();
    let port = payload["port"].as_u64().and_then(|port| u16::try_from(port).ok()).context("the other bot sent no port")?;
    NODE.join_with(Code { id: payload["id"].as_str().unwrap_or_default().to_owned(), addresses, port, key }).await?;
    tell(id, false, "");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_sides_agree_on_a_key_that_others_do_not_get() {
        let (a, b, c) = (Half::new().unwrap(), Half::new().unwrap(), Half::new().unwrap());
        let (public_a, public_b) = (a.public.clone(), b.public.clone());
        let key = a.agree(&public_b, true).unwrap();
        assert_eq!(key, b.agree(&public_a, false).unwrap());
        assert_ne!(key, c.agree(&public_a, false).unwrap());
        assert!(Half::new().unwrap().agree(&[1, 2, 3], true).is_err());
        assert!(Half::new().unwrap().agree(&[0; 32], true).is_err(), "a key that makes the secret predictable");
    }

    #[test]
    fn only_link_messages_are_taken() {
        assert!(!take(&json!({"kind": "event", "payload": {"event": "event_twitch_follow"}})) && !take(&json!({"kind": "macro", "payload": {"event": EVENT}})));
    }
}
