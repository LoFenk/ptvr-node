#[cfg(target_os = "android")]
mod android;
mod capture;
pub mod cli;
mod control;
mod mesh;
mod store;
mod wire;

use anyhow::{Context, Result, bail, ensure};
use libp2p::{PeerId, identity::Keypair};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use store::Store;
use tokio::sync::{Semaphore, mpsc, oneshot};
use wire::*;

type Node = Arc<Engine>;
type PendingPulls = HashMap<(String, u64), Arc<tokio::sync::Mutex<()>>>;
struct Engine {
    key: Keypair,
    me: PeerId,
    db: Mutex<Store>,
    state: Mutex<State>,
    net: mpsc::Sender<mesh::Command>,
    /// Keep a single buyer pipeline per node to serialize payment and deduplication.
    buying: tokio::sync::Mutex<()>,
    pulls: tokio::sync::Mutex<PendingPulls>,
    slots: Arc<Semaphore>,
    home: PathBuf,
    trial: u64,
    api_token: String,
    port: u16,
    stop: tokio::sync::Notify,
}
struct Route {
    card: Card,
    owner: PeerId,
    via: HashMap<PeerId, u64>,
}
struct Published {
    card: Card,
    packets: VecDeque<Stored>,
}
struct Viewing {
    id: String,
    token: String,
    remaining: u64,
    last: Instant,
    clear: HashMap<u64, Vec<u8>>,
    paid: HashMap<u64, PeerId>,
}
#[derive(Default)]
struct State {
    peers: HashSet<PeerId>,
    listeners: Vec<String>,
    routes: HashMap<String, Route>,
    publishing: Option<Published>,
    capture: Option<capture::Running>,
    shutting_down: bool,
    capture_error: Option<String>,
    viewing: Option<Viewing>,
    relay: bool,
    cache: VecDeque<(String, u64, Vec<u8>)>,
    up_limit: u64,
    month_limit: u64,
    next_upload: Option<Instant>,
    hits: u64,
    served: u64,
    relayed: u64,
}
impl Engine {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }
    fn db(&self) -> std::sync::MutexGuard<'_, Store> {
        self.db.lock().unwrap()
    }
    async fn ask(&self, peer: PeerId, req: Request) -> Result<Reply> {
        let (tx, rx) = oneshot::channel();
        self.net
            .try_send(mesh::Command::Ask(peer, req, tx))
            .map_err(|_| anyhow::anyhow!("network busy"))?;
        match tokio::time::timeout(Duration::from_secs(12), rx).await?? {
            Reply::Error(e) => {
                words(&e, 200)?;
                bail!("{e}")
            }
            r => Ok(r),
        }
    }
    fn learn(&self, from: PeerId, card: Card) -> Result<()> {
        card.body.check()?;
        let owner = card.verify()?;
        ensure!(owner != self.me, "own broadcast");
        let id = card.id();
        let mut s = self.lock();
        if let Some(old) = s.routes.get_mut(&id) {
            if old.card.body.revision > card.body.revision || old.card.body.stopped {
                return Ok(());
            }
            if old.card.body.revision == card.body.revision {
                ensure!(old.card.sig == card.sig, "ambiguous announcement");
                old.via.insert(from, now());
                return Ok(());
            }
            card.body.follows(&old.card.body)?;
        }
        ensure!(
            s.routes.len() < 1000 || s.routes.contains_key(&id),
            "directory full"
        );
        let changed = s.routes.get(&id).is_none_or(|r| {
            r.card.body.info != card.body.info
                || r.card.body.nickname != card.body.nickname
                || card.body.stopped
        });
        if changed {
            self.db()
                .update(&id, (!card.body.stopped).then_some(&card))?;
        }
        let row = s.routes.entry(id).or_insert_with(|| Route {
            card: card.clone(),
            owner,
            via: HashMap::new(),
        });
        row.card = card;
        row.via.insert(from, now());
        Ok(())
    }
    fn prune(&self) {
        let mut s = self.lock();
        s.routes.retain(|id, r| {
            r.via.retain(|_, ts| *ts + 12 >= now());
            let fresh = r.card.body.issued + 45 >= now();
            if !fresh {
                let _ = self.db().update(id, None);
            }
            fresh
        });
        if s.viewing
            .as_ref()
            .is_some_and(|w| w.last.elapsed().as_secs() > 60)
        {
            s.viewing = None;
        }
    }
    fn list(&self) -> Vec<Card> {
        let s = self.lock();
        let mut cards = Vec::new();
        if let Some(p) = &s.publishing {
            cards.push(p.card.clone());
        }
        if s.relay {
            cards.extend(
                s.routes
                    .values()
                    .filter(|r| r.via.contains_key(&r.owner) && s.peers.contains(&r.owner))
                    .take(32)
                    .map(|r| r.card.clone()),
            );
        }
        cards
    }
    fn sources(&self, id: &str) -> Result<(Card, PeerId, Vec<PeerId>)> {
        let s = self.lock();
        let r = s.routes.get(id).context("stream unknown")?;
        ensure!(
            !r.card.body.stopped && r.card.body.issued + 45 >= now(),
            "stream ended"
        );
        let mut routes: Vec<_> = r
            .via
            .keys()
            .filter(|p| s.peers.contains(*p))
            .copied()
            .collect();
        routes.sort_by_key(|p| (*p == r.owner, *p));
        ensure!(!routes.is_empty(), "stream unreachable");
        Ok((r.card.clone(), r.owner, routes))
    }
    fn issue(&self, from: PeerId, order: &Signed<Receipt>) -> Result<Reply> {
        let buyer = order.verify()?;
        let r = &order.body;
        ensure!(
            r.expires >= now() && r.expires <= now() + 45 && r.seq > 0,
            "expired receipt"
        );
        let seller = r.seller.parse::<PeerId>()?;
        ensure!(
            (from == buyer && seller == self.me) || (from == seller && seller != self.me),
            "incorrect route"
        );
        let key = {
            let s = self.lock();
            let p = s.publishing.as_ref().context("not live")?;
            ensure!(
                p.card.id() == r.stream && !p.card.body.stopped,
                "stream ended"
            );
            let piece = p
                .packets
                .iter()
                .find(|p| p.meta.seq == r.seq)
                .context("window expired")?;
            ensure!(
                piece.meta.bytes == r.bytes && piece.meta.digest == r.digest,
                "bad delivery"
            );
            piece.key
        };
        let sealed = crypto_box::PublicKey::from(r.recipient)
            .seal(&mut rand::rngs::OsRng, &key)
            .map_err(|_| anyhow::anyhow!("seal failed"))?;
        // Serialize final authorization with Stop. Do not charge a buyer after
        // the publisher has invalidated this session during key sealing.
        let state = self.lock();
        ensure!(
            state
                .publishing
                .as_ref()
                .is_some_and(|p| !p.card.body.stopped && p.card.id() == r.stream),
            "stream ended"
        );
        let remaining = self.db().settle(buyer, r, self.trial)?;
        Ok(Reply::Key(Signed::sign(
            &self.key,
            Grant {
                receipt: hash(&order.sig),
                sealed,
                remaining,
            },
        )?))
    }
    async fn serve(&self, peer: PeerId, q: Request) -> Result<Reply> {
        match q {
            Request::List => Ok(Reply::Listings(self.list())),
            Request::Balance(id) => {
                ensure!(
                    id == peer.to_string(),
                    "only the wallet owner can query a balance"
                );
                Ok(Reply::Balance(self.db().balance(&id, self.trial)?))
            }
            Request::Allocate(order) => {
                ensure!(order.verify()? == peer, "sender mismatch");
                let a = order.body;
                ensure!(
                    a.publisher == self.me.to_string() && (now()..=now() + 45).contains(&a.expires),
                    "invalid or expired allocation"
                );
                let remaining = self
                    .db()
                    .allocate(peer, a.to.parse()?, a.total, self.trial)?;
                Ok(Reply::Allocated {
                    total: a.total,
                    remaining,
                })
            }
            Request::Get { stream, seq } => {
                ensure!(stream.len() == 64, "bad id");
                let local = {
                    let s = self.lock();
                    s.publishing
                        .as_ref()
                        .filter(|p| p.card.id() == stream && !p.card.body.stopped)
                        .and_then(|p| {
                            p.packets
                                .iter()
                                .find(|p| p.meta.seq == seq)
                                .map(|p| p.data.clone())
                        })
                };
                let relay = local.is_none();
                let data = if let Some(buf) = local {
                    buf
                } else {
                    self.relay_fetch(peer, &stream, seq).await?
                };
                let n = data.len() as u64;
                let wait = {
                    let mut s = self.lock();
                    ensure!(!relay || s.relay, "relay paused");
                    let start = s
                        .next_upload
                        .unwrap_or_else(Instant::now)
                        .max(Instant::now());
                    let cost = Duration::from_secs_f64(n as f64 / s.up_limit as f64);
                    let end = start + cost;
                    let wait = end.saturating_duration_since(Instant::now());
                    ensure!(wait <= Duration::from_secs(8), "upload saturated");
                    self.db().record(n, 0, s.month_limit)?;
                    s.next_upload = Some(end);
                    wait
                };
                if wait > Duration::from_millis(2) {
                    tokio::time::sleep(wait).await;
                }
                let mut s = self.lock();
                if relay {
                    ensure!(s.relay, "relay paused");
                    s.relayed += n;
                }
                if !relay {
                    ensure!(
                        s.publishing
                            .as_ref()
                            .is_some_and(|p| !p.card.body.stopped && p.card.id() == stream),
                        "stream ended"
                    );
                }
                s.served += n;
                Ok(Reply::Data(data))
            }
            Request::Pay(receipt) => {
                if receipt.body.seller == self.me.to_string()
                    && self.lock().routes.contains_key(&receipt.body.stream)
                {
                    ensure!(receipt.verify()? == peer, "viewer mismatch");
                    let (_, owner, _) = self.sources(&receipt.body.stream)?;
                    ensure!(owner != peer, "invalid payment loop");
                    self.ask(owner, Request::Pay(receipt)).await
                } else {
                    self.issue(peer, &receipt)
                }
            }
        }
    }
    async fn relay_fetch(&self, peer: PeerId, id: &str, seq: u64) -> Result<Vec<u8>> {
        let (card, owner, _) = self.sources(id)?;
        {
            let s = self.lock();
            ensure!(
                peer != owner && s.relay && s.peers.contains(&owner),
                "no relay route"
            );
        }
        let p = card.body.get(seq).context("outside relay window")?;
        let lock = {
            let mut all = self.pulls.lock().await;
            all.retain(|_, l| Arc::strong_count(l) > 1);
            all.entry((id.to_owned(), seq)).or_default().clone()
        };
        let _hold = lock.lock().await;
        {
            let mut s = self.lock();
            if let Some((_, _, buf)) = s.cache.iter().find(|(i, n, _)| i == id && *n == seq) {
                let data = buf.clone();
                s.hits += 1;
                return Ok(data);
            }
        }
        let data = self.fetch(owner, id, p).await?;
        let mut s = self.lock();
        ensure!(s.relay, "relay paused");
        while s.cache.len() >= 48
            || s.cache.iter().map(|x| x.2.len()).sum::<usize>() + data.len() > 64 * 1024 * 1024
        {
            s.cache.pop_front();
        }
        s.cache.push_back((id.to_owned(), seq, data.clone()));
        Ok(data)
    }
    async fn fetch(&self, peer: PeerId, id: &str, p: &Part) -> Result<Vec<u8>> {
        let cap = self.lock().month_limit;
        self.db()
            .record(0, p.bytes + if p.seq == 0 { 0 } else { 16 }, cap)?;
        let Reply::Data(buf) = self
            .ask(
                peer,
                Request::Get {
                    stream: id.to_owned(),
                    seq: p.seq,
                },
            )
            .await?
        else {
            bail!("bad reply")
        };
        ensure!(p.matches(&buf), "failed integrity check");
        Ok(buf)
    }
    pub(crate) async fn play(&self, token: &str, seq: u64) -> Result<Vec<u8>> {
        let _hold = self.buying.lock().await;
        let (id, previous) = {
            let mut s = self.lock();
            let w = s
                .viewing
                .as_mut()
                .filter(|w| w.token == token)
                .context("session closed")?;
            w.last = Instant::now();
            if let Some(buf) = w.clear.get(&seq) {
                return Ok(buf.clone());
            }
            (w.id.clone(), w.paid.get(&seq).copied())
        };
        let (card, owner, mut routes) = self.sources(&id)?;
        let part = card.body.get(seq).context("outside live window")?;
        if seq != 0 && previous.is_none() {
            let s = self.lock();
            let session = s
                .viewing
                .as_ref()
                .filter(|w| w.token == token)
                .context("session closed")?;
            ensure!(part.bytes <= session.remaining, "session spend limit");
        }
        if let Some(source) = previous {
            routes.retain(|s| *s == source)
        }
        let n = routes.iter().filter(|&&r| r != owner).count();
        if n > 1 {
            routes[..n].rotate_left(seq as usize % n);
        }
        let mut chosen = None;
        // Keep retries bounded even if many peers advertise an unavailable route.
        let fallback = routes.contains(&owner) && routes.first() != Some(&owner);
        if fallback {
            routes.truncate(1);
            routes.push(owner);
        }
        for peer in routes.into_iter().take(2) {
            ensure!(
                self.lock()
                    .viewing
                    .as_ref()
                    .is_some_and(|w| w.token == token),
                "session closed"
            );
            if let Ok(bytes) = self.fetch(peer, &id, part).await {
                chosen = Some((peer, bytes));
                break;
            }
        }
        let (seller, data) = chosen.context("no working media route")?;
        let clear = if seq == 0 {
            data
        } else {
            let secret = crypto_box::SecretKey::generate(&mut rand::rngs::OsRng);
            let receipt = Signed::sign(
                &self.key,
                Receipt {
                    stream: id.clone(),
                    seq,
                    digest: part.digest.clone(),
                    bytes: part.bytes,
                    seller: seller.to_string(),
                    recipient: secret.public_key().to_bytes(),
                    expires: now() + 30,
                },
            )?;
            let expected = hash(&receipt.sig);
            {
                let mut s = self.lock();
                let w = s
                    .viewing
                    .as_mut()
                    .filter(|w| w.token == token)
                    .context("session closed")?;
                if previous.is_none() {
                    ensure!(part.bytes <= w.remaining, "session spend limit");
                    w.remaining -= part.bytes;
                    w.paid.insert(seq, seller);
                }
            }
            let Reply::Key(grant) = self.ask(seller, Request::Pay(receipt)).await? else {
                bail!("key unavailable")
            };
            ensure!(
                grant.verify()? == owner
                    && grant.body.receipt == expected
                    && grant.body.sealed.len() == 80,
                "invalid grant"
            );
            let key = secret
                .unseal(&grant.body.sealed)
                .map_err(|_| anyhow::anyhow!("wrong recipient"))?;
            unlock(&id, part, &data, &key)?
        };
        let mut s = self.lock();
        let w = s
            .viewing
            .as_mut()
            .filter(|w| w.token == token)
            .context("session closed")?;
        let first = card.body.parts.first().map(|p| p.seq).unwrap_or(1);
        w.clear.retain(|n, _| *n == 0 || *n >= first);
        w.paid.retain(|n, _| *n >= first);
        w.clear.insert(seq, clear.clone());
        Ok(clear)
    }
}
