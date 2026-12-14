use anyhow::{Context, Result, bail, ensure};
use chacha20poly1305::{
    KeyInit, XChaCha20Poly1305, XNonce,
    aead::{Aead, Payload},
};
use libp2p::{
    PeerId,
    identity::{Keypair, PublicKey},
};
use rand::{RngCore, rngs::OsRng};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX: usize = 8 * 1024 * 1024;
pub const INIT: usize = 256 * 1024;
pub const PARTS: usize = 6;
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
pub fn random<const N: usize>() -> [u8; N] {
    let mut buf = [0; N];
    OsRng.fill_bytes(&mut buf);
    buf
}
pub fn token() -> String {
    hex::encode(random::<24>())
}
pub fn hash(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}
pub fn words(s: &str, n: usize) -> Result<()> {
    ensure!(
        s.len() <= n
            && !s
                .chars()
                .any(|c| c.is_control()
                    || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')),
        "invalid or oversized metadata"
    );
    Ok(())
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Info {
    pub title: String,
    pub description: String,
    pub tags: Vec<String>,
    pub projection: u16,
    pub layout: String,
}
impl Info {
    pub fn check(&self) -> Result<()> {
        words(&self.title, 160)?;
        ensure!(!self.title.trim().is_empty(), "title required");
        words(&self.description, 1024)?;
        ensure!(self.tags.len() <= 8, "too many tags");
        for tag in &self.tags {
            words(tag, 32)?;
            ensure!(!tag.trim().is_empty(), "empty tag")
        }
        ensure!(
            matches!(
                (self.projection, self.layout.as_str()),
                (0 | 360, "mono") | (180, "mono" | "sbs-lr")
            ),
            "expected flat mono, 360 mono, 180 mono, or 180 sbs-lr"
        );
        Ok(())
    }
}
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Part {
    pub seq: u64,
    pub bytes: u64,
    pub digest: String,
    pub nonce: [u8; 24],
}
impl Part {
    fn check(&self) -> Result<()> {
        ensure!(
            self.bytes > 0
                && self.bytes
                    <= if self.seq == 0 {
                        INIT as u64
                    } else {
                        MAX as u64
                    }
                && self.digest.len() == 64
                && self.digest.bytes().all(|b| b.is_ascii_hexdigit()),
            "bad fragment"
        );
        Ok(())
    }
    pub fn matches(&self, data: &[u8]) -> bool {
        data.len() == self.bytes as usize + if self.seq == 0 { 0 } else { 16 }
            && hash(data) == self.digest
    }
}
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Live {
    pub session: String,
    pub nickname: String,
    pub info: Info,
    pub revision: u64,
    pub issued: u64,
    pub init: Part,
    pub parts: Vec<Part>,
    pub stopped: bool,
    pub test_credit: u64,
}
impl Live {
    pub fn check(&self) -> Result<()> {
        self.info.check()?;
        words(&self.nickname, 48)?;
        ensure!(
            self.session.len() == 32 && self.session.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid session"
        );
        ensure!(
            self.issued <= now() + 10 && self.issued + 45 >= now(),
            "stale or future announcement"
        );
        ensure!(
            self.init.seq == 0 && (1..=PARTS).contains(&self.parts.len()),
            "bad manifest"
        );
        self.init.check()?;
        let mut prev = 0;
        for p in &self.parts {
            p.check()?;
            ensure!(
                p.seq > 0 && p.seq < u64::MAX / 2 && (prev == 0 || p.seq == prev + 1),
                "bad sequence"
            );
            prev = p.seq;
        }
        Ok(())
    }
    /// The same stream ID must keep the same decoder configuration, media
    /// history and projection. Missed revisions are permitted.
    pub fn follows(&self, old: &Self) -> Result<()> {
        ensure!(
            self.session == old.session
                && self.init == old.init
                && self.info == old.info
                && self.nickname == old.nickname
                && self.test_credit == old.test_credit,
            "stream changed configuration"
        );
        ensure!(
            self.revision > old.revision
                && !old.stopped
                && self.parts.first().map(|p| p.seq) >= old.parts.first().map(|p| p.seq)
                && self.parts.last().map(|p| p.seq) >= old.parts.last().map(|p| p.seq),
            "stream moved backwards"
        );
        for part in &self.parts {
            ensure!(
                old.get(part.seq).is_none_or(|prior| prior == part),
                "fragment changed"
            );
        }
        Ok(())
    }
    pub fn get(&self, seq: u64) -> Option<&Part> {
        if seq == 0 {
            Some(&self.init)
        } else {
            self.parts.iter().find(|p| p.seq == seq)
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Signed<T> {
    pub key: Vec<u8>,
    pub body: T,
    pub sig: Vec<u8>,
}
pub trait Domain {
    const NAME: &'static str;
}
impl Domain for Live {
    const NAME: &'static str = "live";
}
impl Domain for Receipt {
    const NAME: &'static str = "receipt";
}
impl Domain for Grant {
    const NAME: &'static str = "grant";
}
impl Domain for Allocation {
    const NAME: &'static str = "allocation";
}
impl<T: Serialize + Domain> Signed<T> {
    fn message(body: &T) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&("ptvr-lab-v1", T::NAME, body))?)
    }
    pub fn sign(kp: &Keypair, body: T) -> Result<Self> {
        Ok(Self {
            key: kp.public().encode_protobuf(),
            sig: kp.sign(&Self::message(&body)?)?,
            body,
        })
    }
    pub fn verify(&self) -> Result<PeerId> {
        ensure!(
            self.key.len() == 36 && self.sig.len() == 64,
            "bad signature size"
        );
        let key = PublicKey::try_decode_protobuf(&self.key)?;
        ensure!(
            key.verify(&Self::message(&self.body)?, &self.sig),
            "bad signature"
        );
        Ok(key.to_peer_id())
    }
}
pub type Card = Signed<Live>;
impl Card {
    /// Public, signed bytes for offline verification by independent clients.
    /// Preserve the exact serialization so metadata needs no re-encoding.
    pub fn export(&self) -> Result<serde_json::Value> {
        self.body.check()?;
        let owner = self.verify()?;
        Ok(serde_json::json!({
            "id":self.id(), "publisher":owner.to_string(),
            "public_key":hex::encode(&self.key),
            "message":hex::encode(Self::message(&self.body)?),
            "signature":hex::encode(&self.sig),
        }))
    }
    pub fn id(&self) -> String {
        hash(&[self.key.as_slice(), self.body.session.as_bytes()].concat())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Receipt {
    // Part of the signed message. A relay cannot turn a free request into a payment.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lan: bool,
    // A local relay forwarding a remote broadcast does not earn credit.
    // In that case the publisher is the paid seller and this is the LAN hop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    pub stream: String,
    pub seq: u64,
    pub digest: String,
    pub bytes: u64,
    pub seller: String,
    pub recipient: [u8; 32],
    pub expires: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Grant {
    pub receipt: String,
    pub sealed: Vec<u8>,
    pub remaining: u64,
}
/// A lifetime total at one publisher, safe to retry after a dropped reply.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Allocation {
    pub publisher: String,
    pub to: String,
    pub total: u64,
    pub expires: u64,
}
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Preview {
    pub stream: String,
    pub captured: u64,
    pub digest: String,
}
impl Domain for Preview {
    const NAME: &'static str = "preview";
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Thumbnail {
    pub proof: Signed<Preview>,
    #[serde(with = "serde_bytes")]
    pub jpeg: Vec<u8>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub enum Request {
    Directory,
    Thumbnail(String),
    List,
    Get { stream: String, seq: u64 },
    Pay(Signed<Receipt>),
    Balance(String),
    Allocate(Signed<Allocation>),
}
#[derive(Debug, Serialize, Deserialize)]
pub enum Reply {
    Directory {
        cards: Vec<Card>,
        local: Vec<String>,
        income: u64,
        #[serde(default)]
        speed_test: bool,
    },
    Thumbnail(Thumbnail),
    Listings(Vec<Card>),
    Data(#[serde(with = "serde_bytes")] Vec<u8>),
    Key(Signed<Grant>),
    Balance(u64),
    Allocated {
        total: u64,
        remaining: u64,
    },
    Error(String),
}
pub struct Stored {
    pub meta: Part,
    pub data: Vec<u8>,
    pub key: [u8; 32],
}
fn aad(id: &str, seq: u64) -> Vec<u8> {
    format!("ptvr-v1/{id}/{seq}").into_bytes()
}
impl Stored {
    pub fn new(id: &str, seq: u64, plain: Vec<u8>) -> Result<Self> {
        let key = random::<32>();
        let nonce = random::<24>();
        let bytes = plain.len() as u64;
        let data = if seq == 0 {
            plain
        } else {
            XChaCha20Poly1305::new((&key).into())
                .encrypt(
                    XNonce::from_slice(&nonce),
                    Payload {
                        msg: &plain,
                        aad: &aad(id, seq),
                    },
                )
                .map_err(|_| anyhow::anyhow!("encryption failed"))?
        };
        let meta = Part {
            seq,
            bytes,
            digest: hash(&data),
            nonce,
        };
        meta.check()?;
        Ok(Self { meta, data, key })
    }
}
pub fn unlock(id: &str, p: &Part, data: &[u8], key: &[u8]) -> Result<Vec<u8>> {
    ensure!(p.matches(data), "ciphertext mismatch");
    if key.len() != 32 {
        bail!("invalid key")
    }
    XChaCha20Poly1305::new_from_slice(key)
        .ok()
        .context("bad key")?
        .decrypt(
            XNonce::from_slice(&p.nonce),
            Payload {
                msg: data,
                aad: &aad(id, p.seq),
            },
        )
        .ok()
        .context("fragment authentication failed")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn immutable_live_history() -> Result<()> {
        let mut old = Live {
            session: "01".repeat(16),
            nickname: "cam".into(),
            info: Info {
                title: "Feed".into(),
                description: String::new(),
                tags: vec![],
                projection: 360,
                layout: "mono".into(),
            },
            issued: now(),
            revision: 1,
            init: Stored::new("s", 0, vec![1])?.meta,
            parts: vec![Stored::new("s", 1, vec![2])?.meta],
            stopped: false,
            test_credit: 0,
        };
        old.check()?;
        let mut new = old.clone();
        new.parts.push(Stored::new("s", 2, vec![3])?.meta);
        new.revision += 1;
        new.follows(&old)?;
        let mut changed = new.clone();
        changed.parts[0].bytes += 1;
        assert!(changed.follows(&old).is_err());
        changed = new.clone();
        changed.info.projection = 180;
        assert!(changed.follows(&old).is_err());
        new.parts.remove(0);
        new.follows(&old)?;
        old.revision = 3;
        assert!(old.follows(&new).is_err());
        old.parts.clear();
        assert!(old.check().is_err());
        Ok(())
    }
    #[test]
    fn tampering() {
        let packet = Stored::new("s", 2, vec![77; 512]).unwrap();
        assert_eq!(
            unlock("s", &packet.meta, &packet.data, &packet.key).unwrap(),
            vec![77; 512]
        );
        assert!(unlock("other", &packet.meta, &packet.data, &packet.key).is_err());
        let mut data = packet.data.clone();
        data[0] ^= 1;
        assert!(unlock("s", &packet.meta, &data, &packet.key).is_err());
        let mut s = Signed::sign(
            &Keypair::generate_ed25519(),
            Grant {
                sealed: vec![3],
                receipt: "x".into(),
                remaining: 1,
            },
        )
        .unwrap();
        s.verify().unwrap();
        s.body.remaining += 1;
        assert!(s.verify().is_err());
    }
}
