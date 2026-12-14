//! A short measurement over an existing connection. Keep the
//! media RPC's 4 KiB request limit intact and never fetch a public test URL.
use super::*;
use libp2p::{StreamProtocol, request_response as rr};
use rand::{RngCore, rngs::OsRng};
use serde::{Deserialize, Serialize};

const SIZE: usize = 250_000;
const TIMEOUT: Duration = Duration::from_secs(8);
const BUSY: &str = "speed test busy";
const LIMIT: &str = "speed test data limit";

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Probe {
    Ping {
        lan: bool,
    },
    Upload {
        lan: bool,
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
    },
    Download([u8; 32]),
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Response {
    Ready,
    Receipt([u8; 32]),
    Data(#[serde(with = "serde_bytes")] Vec<u8>),
    Busy,
    Limit,
}

pub(crate) fn protocol() -> rr::cbor::Behaviour<Probe, Response> {
    let limit = SIZE as u64 + 128;
    rr::Behaviour::with_codec(
        rr::cbor::codec::Codec::default()
            .set_request_size_maximum(limit)
            .set_response_size_maximum(limit),
        [(
            StreamProtocol::new("/ptvr/speed/1"),
            rr::ProtocolSupport::Full,
        )],
        rr::Config::default()
            .with_request_timeout(TIMEOUT)
            .with_max_concurrent_streams(2),
    )
}

// One short-lived echo for the whole node. A small request can never cause
// a large response without a full upload from the same authenticated peer.
struct Echo {
    peer: PeerId,
    lan: bool,
    created: Instant,
    token: [u8; 32],
    data: Vec<u8>,
}
#[derive(Default)]
pub(crate) struct Tests {
    echo: Option<Echo>,
    incoming: Option<Instant>,
    outgoing: Option<Instant>,
}
impl Tests {
    pub fn disconnected(&mut self, peer: PeerId) {
        if self.echo.as_ref().is_some_and(|e| e.peer == peer) {
            self.echo = None;
        }
    }
    pub fn expire(&mut self) {
        if self
            .echo
            .as_ref()
            .is_some_and(|e| e.created.elapsed() >= TIMEOUT)
        {
            self.echo = None;
        }
    }
    fn take(&mut self, peer: PeerId, lan: bool, token: [u8; 32]) -> Option<Vec<u8>> {
        self.expire();
        let e = self.echo.as_ref()?;
        if e.peer != peer || e.token != token || e.lan != lan {
            return None;
        }
        self.echo.take().map(|e| e.data)
    }
}

fn cooldown(s: &State, lan: bool) -> Duration {
    // Bound average diagnostic upload even with a very low configured limit.
    Duration::from_secs(if lan { 5 } else { 30 }).max(Duration::from_secs_f64(
        SIZE as f64 / s.up_limit.max(1) as f64,
    ))
}

impl Engine {
    fn test_capacity(&self, s: &State, lan: bool) -> bool {
        lan || self.db().usage().is_ok_and(|(up, down)| {
            up.saturating_add(down).saturating_add(2 * SIZE as u64) <= s.month_limit
        })
    }

    // Diagnostics count toward the internet data cap, never toward video
    // credit, relay earnings or the live media rate in the bottom bar.
    fn count_sample(&self, s: &State, lan: bool, upload: bool) -> Result<()> {
        if !lan {
            let n = SIZE as u64;
            let (up, down) = if upload { (n, 0) } else { (0, n) };
            self.db()
                .record(up, down, s.month_limit)
                .map_err(|_| anyhow::anyhow!(LIMIT))?;
        }
        Ok(())
    }

    pub fn answer_probe(&self, peer: PeerId, request: Probe) -> Response {
        let mut s = self.lock();
        if !s.peers.contains(&peer) || s.shutting_down {
            return Response::Busy;
        }
        let lan = s.local(&peer);
        if let Probe::Download(token) = request {
            let Some(bytes) = s.tests.take(peer, lan, token) else {
                return Response::Busy;
            };
            if self.count_sample(&s, lan, true).is_err() {
                return Response::Limit;
            }
            return Response::Data(bytes);
        }
        s.tests.expire();
        if s.tests.echo.is_some() || s.tests.incoming.is_some_and(|until| until > Instant::now()) {
            return Response::Busy;
        }
        // Reject inconsistent route classifications before either end
        // treats what was presented as a LAN check as metered data.
        if matches!(request, Probe::Ping { lan: remote } | Probe::Upload {lan:remote, ..} if lan != remote)
        {
            return Response::Busy;
        }
        if !self.test_capacity(&s, lan) {
            return Response::Limit;
        }
        let Probe::Upload { data, .. } = request else {
            return Response::Ready;
        };
        if data.len() != SIZE {
            return Response::Busy;
        }
        if self.count_sample(&s, lan, false).is_err() {
            return Response::Limit;
        }
        let token = random();
        let created = Instant::now();
        s.tests.incoming = Some(created + cooldown(&s, lan));
        s.tests.echo = Some(Echo {
            peer,
            lan,
            created,
            token,
            data,
        });
        Response::Receipt(token)
    }

    async fn probe(&self, peer: PeerId, lan: bool, request: Probe) -> Result<Response> {
        let (tx, rx) = oneshot::channel();
        {
            let s = self.lock();
            ensure!(
                s.peers.contains(&peer) && s.local(&peer) == lan,
                "connection changed"
            );
            let slot = self.net.try_reserve().map_err(|_| anyhow::anyhow!(BUSY))?;
            if matches!(request, Probe::Upload { .. }) {
                self.count_sample(&s, lan, true)?;
            }
            slot.send(mesh::Command::Probe(peer, lan, request, tx));
        }
        match rx.await? {
            Response::Busy => bail!(BUSY),
            Response::Limit => bail!(LIMIT),
            response => Ok(response),
        }
    }

    pub async fn speed_test(&self, target: Option<PeerId>, lan_only: bool) -> Result<Value> {
        let (peer, lan) = {
            let mut s = self.lock();
            let peer = target
                .or_else(|| s.test_target())
                .context("no compatible device connected")?;
            ensure!(
                s.links.get(&peer).is_some_and(|l| l.speed_test),
                "device unavailable"
            );
            let lan = s.local(&peer);
            ensure!(!lan_only || lan, "local device disconnected");
            ensure!(self.test_capacity(&s, lan), LIMIT);
            ensure!(
                s.tests.outgoing.is_none_or(|until| until <= Instant::now()),
                BUSY
            );
            s.tests.outgoing = Some(Instant::now() + cooldown(&s, lan).max(TIMEOUT));
            (peer, lan)
        };
        tokio::time::timeout(TIMEOUT, async {
            let mut data = vec![0; SIZE];
            OsRng.fill_bytes(&mut data);
            let start = Instant::now();
            ensure!(
                matches!(
                    self.probe(peer, lan, Probe::Ping { lan }).await?,
                    Response::Ready
                ),
                "probe failed"
            );
            let ping = start.elapsed();
            let upload = Probe::Upload {
                lan,
                data: data.clone(),
            };
            let start = Instant::now();
            let Response::Receipt(token) = self.probe(peer, lan, upload).await? else {
                bail!("missing receipt")
            };
            let up = start.elapsed();
            let start = Instant::now();
            let Response::Data(received) = self.probe(peer, lan, Probe::Download(token)).await?
            else {
                bail!("missing sample")
            };
            let down = start.elapsed();
            ensure!(received == data, "invalid speed sample");
            let s = self.lock();
            ensure!(
                s.peers.contains(&peer) && s.local(&peer) == lan,
                "connection changed"
            );
            self.count_sample(&s, lan, false)?;
            // Include request overhead. A short transfer is an estimate of
            // app throughput, not a projection of a sustained line rate.
            let mbps = |elapsed: Duration| SIZE as f64 * 8e-6 / elapsed.as_secs_f64().max(1e-6);
            Ok(
                json!({"peer":peer.to_string(), "lan":lan, "bytes_each_way":SIZE,
                "upload_mbps":mbps(up), "download_mbps":mbps(down),
                "latency_ms":ping.as_secs_f64()*1000.}),
            )
        })
        .await
        .context("speed test timed out")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_is_private_one_shot_and_expires() {
        let peer = PeerId::random();
        let token = random();
        let sample = || Echo {
            peer,
            lan: true,
            token,
            data: vec![5; SIZE],
            created: Instant::now(),
        };
        let mut tests = Tests {
            echo: Some(sample()),
            ..Default::default()
        };
        assert!(tests.take(PeerId::random(), true, token).is_none());
        assert!(tests.take(peer, false, token).is_none());
        assert!(tests.take(peer, true, random()).is_none());
        assert_eq!(tests.take(peer, true, token).unwrap().len(), SIZE);
        assert!(tests.take(peer, true, token).is_none());
        tests.echo = Some(Echo {
            created: Instant::now() - TIMEOUT,
            ..sample()
        });
        assert!(tests.take(peer, true, token).is_none());
    }
}
