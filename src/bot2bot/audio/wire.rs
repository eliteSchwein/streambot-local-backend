//! The connection that carries sound to a paired bot: a websocket on the REST port. Both sides prove that they know the
//! key of the pairing, then everything is encrypted with a key made for this connection only.
use super::super::lan::{is_signed, mac, nonce, sign, Contact, Key};
use anyhow::{anyhow, bail, ensure, Result};
use aws_lc_rs::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use hmac::Mac;
use serde::{Deserialize, Serialize};
use serde_json::json;

pub const PATH: &str = "/bot2bot/lan/audio";
pub const SAMPLE_RATE: u32 = 48_000;
/// More than a block of sound or the list of streams needs.
pub const MAX_MESSAGE: usize = 64 * 1024;
pub const MAX_STREAMS: usize = 17;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Source {
    /// What is linked to the bot on the audio page.
    Mix,
    Microphone { id: String, name: String },
}

impl Source {
    pub fn channels(&self) -> usize { match self { Self::Mix => 2, Self::Microphone { .. } => 1 } }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Stream { pub index: u8, #[serde(flatten)] pub source: Source }

#[derive(Debug, PartialEq)]
pub enum Message<'a> {
    /// Everything that is sent from now on.
    Streams(Vec<Stream>),
    /// 16 bit samples. None at all: a pause follows.
    Sound(u8, &'a [u8]),
}

#[derive(Serialize, Deserialize)]
pub struct Hello { from: String, to: String, nonce: String, mac: String }

#[derive(Serialize, Deserialize)]
pub struct Welcome { nonce: String, error: String, mac: String }

impl Hello {
    pub fn new(contact: &Contact) -> Self {
        let nonce = nonce();
        let mac = sign(&contact.key, json!(["audio", contact.own_id, contact.id, nonce]));
        Self { from: contact.own_id.clone(), to: contact.id.clone(), nonce, mac }
    }

    pub fn from(&self) -> &str { &self.from }

    /// `contact` is the bot that says it sent this.
    pub fn is_valid(&self, contact: &Contact) -> bool {
        self.to == contact.own_id && self.from == contact.id && is_signed(&contact.key, json!(["audio", self.from, self.to, self.nonce]), &self.mac)
    }

    /// The other side checks it, so a refusal cannot be forged either.
    pub fn welcome(&self, contact: &Contact, error: &str) -> (Welcome, Result<Cipher>) {
        let own = nonce();
        let mac = sign(&contact.key, json!(["audio-welcome", self.nonce, own, error]));
        let cipher = Cipher::new(&contact.key, &self.nonce, &own);
        (Welcome { nonce: own, error: error.to_owned(), mac }, cipher)
    }

    pub fn accept(&self, contact: &Contact, welcome: &Welcome) -> Result<Cipher> {
        ensure!(is_signed(&contact.key, json!(["audio-welcome", self.nonce, welcome.nonce, welcome.error]), &welcome.mac), "the other bot sent a wrong signature");
        if !welcome.error.is_empty() { bail!("{}", welcome.error); }
        Cipher::new(&contact.key, &self.nonce, &welcome.nonce)
    }
}

/// Encrypts or decrypts the messages of one connection, which only go from the sender to the receiver. The message number
/// is part of it: repeated, missing or reordered messages are refused.
pub struct Cipher { key: LessSafeKey, count: u64 }

impl Cipher {
    fn new(pairing: &Key, sender: &str, receiver: &str) -> Result<Self> {
        let key = mac(pairing, json!(["audio-key", sender, receiver])).finalize().into_bytes();
        Ok(Self { key: LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, &key).map_err(|_| anyhow!("no key for the connection"))?), count: 0 })
    }

    fn next(&mut self) -> Nonce {
        let mut bytes = [0; 12];
        bytes[4..].copy_from_slice(&self.count.to_be_bytes());
        self.count += 1;
        Nonce::assume_unique_for_key(bytes)
    }

    pub fn seal(&mut self, message: &Message) -> Result<Vec<u8>> {
        let mut data = match message {
            Message::Streams(streams) => [&[0], serde_json::to_vec(streams)?.as_slice()].concat(),
            Message::Sound(index, samples) => [&[1, *index], *samples].concat(),
        };
        let nonce = self.next();
        self.key.seal_in_place_append_tag(nonce, Aad::empty(), &mut data).map_err(|_| anyhow!("encryption failed"))?;
        Ok(data)
    }

    pub fn open<'a>(&mut self, data: &'a mut [u8]) -> Result<Message<'a>> {
        let nonce = self.next();
        let data: &[u8] = self.key.open_in_place(nonce, Aad::empty(), data).map_err(|_| anyhow!("a message was changed on the way"))?;
        match data {
            [0, list @ ..] => {
                let streams: Vec<Stream> = serde_json::from_slice(list)?;
                ensure!(streams.len() <= MAX_STREAMS, "too many streams");
                Ok(Message::Streams(streams))
            }
            [1, index, samples @ ..] => Ok(Message::Sound(*index, samples)),
            _ => bail!("unknown message"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn contacts() -> (Contact, Contact) {
        let contact = |own: &str, id: &str| Contact { own_id: own.into(), id: id.into(), address: Ipv4Addr::LOCALHOST, port: 1, key: [7; 32] };
        (contact("a", "b"), contact("b", "a"))
    }

    fn connect() -> (Cipher, Cipher) {
        let (a, b) = contacts();
        let hello = Hello::new(&a);
        assert!(hello.is_valid(&b));
        let (welcome, receiver) = hello.welcome(&b, "");
        (hello.accept(&a, &welcome).unwrap(), receiver.unwrap())
    }

    #[test]
    fn sound_and_streams_arrive_encrypted() {
        let (mut sender, mut receiver) = connect();
        let streams = vec![Stream { index: 0, source: Source::Mix }, Stream { index: 1, source: Source::Microphone { id: "m".into(), name: "Desk".into() } }];
        let mut sealed = sender.seal(&Message::Streams(streams.clone())).unwrap();
        assert!(!String::from_utf8_lossy(&sealed).contains("Desk"));
        assert_eq!(receiver.open(&mut sealed).unwrap(), Message::Streams(streams));
        let mut sealed = sender.seal(&Message::Sound(1, &[1, 2, 3, 4])).unwrap();
        assert_eq!(receiver.open(&mut sealed).unwrap(), Message::Sound(1, &[1, 2, 3, 4]));
    }

    #[test]
    fn changed_and_repeated_messages_are_refused() {
        let (mut sender, mut receiver) = connect();
        let sealed = sender.seal(&Message::Sound(0, &[1; 8])).unwrap();
        receiver.open(&mut sealed.clone()).unwrap();
        assert!(receiver.open(&mut sealed.clone()).is_err(), "repeated");
        let (mut sender, mut receiver) = connect();
        let mut sealed = sender.seal(&Message::Sound(0, &[1; 8])).unwrap();
        sealed[1] ^= 1;
        assert!(receiver.open(&mut sealed).is_err());
        assert!(connect().1.open(&mut sealed.clone()).is_err(), "another connection");
    }

    #[test]
    fn only_the_paired_bot_can_connect_and_a_refusal_is_genuine() {
        let (a, b) = contacts();
        let stranger = Contact { key: [8; 32], ..a.clone() };
        assert!(!Hello::new(&stranger).is_valid(&b));
        assert!(!Hello::new(&Contact { id: "c".into(), ..a.clone() }).is_valid(&b));
        let hello = Hello::new(&a);
        let (mut welcome, _) = hello.welcome(&b, "not wanted");
        assert_eq!(hello.accept(&a, &welcome).err().unwrap().to_string(), "not wanted");
        welcome.error.clear();
        assert!(hello.accept(&a, &welcome).is_err());
    }
}
