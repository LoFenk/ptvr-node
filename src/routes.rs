use super::*;
use if_addrs::IfAddr;
use libp2p::{Multiaddr, multiaddr::Protocol, swarm::ConnectionId};
use std::net::IpAddr;

fn on_link(remote: IpAddr, local: IpAddr, prefix: u8) -> bool {
    match (remote, local) {
        (IpAddr::V4(r), IpAddr::V4(l)) if (1..=32).contains(&prefix) => {
            (r.is_private() || r.is_link_local())
                && (l.is_private() || l.is_link_local())
                && (u32::from(l) ^ u32::from(r)).leading_zeros() >= prefix as u32
        }
        (IpAddr::V6(r), IpAddr::V6(l)) if (1..=128).contains(&prefix) => {
            (r.is_unique_local() || r.is_unicast_link_local())
                && (l.is_unique_local() || l.is_unicast_link_local())
                && (u128::from(l) ^ u128::from(r)).leading_zeros() >= prefix as u32
        }
        _ => false,
    }
}

// Only an authenticated transport endpoint may establish LAN eligibility.
// Do not use a peer's discovery message or its advertised listen addresses.
pub(crate) fn is_local(addr: &Multiaddr, meter_loopback: bool) -> bool {
    let ip = match addr.iter().next() {
        Some(Protocol::Ip4(ip)) => IpAddr::V4(ip),
        Some(Protocol::Ip6(ip)) => IpAddr::V6(ip),
        _ => return false,
    };
    if addr.iter().any(|p| matches!(p, Protocol::P2pCircuit)) {
        return false;
    }
    if ip.is_loopback() {
        return !meter_loopback;
    }
    if_addrs::get_if_addrs().is_ok_and(|list| {
        list.iter().any(|iface| {
            if iface.is_loopback() || iface.is_p2p() || !iface.is_oper_up() {
                return false;
            }
            let prefix = match &iface.addr {
                IfAddr::V4(a) => a.prefixlen,
                IfAddr::V6(a) => a.prefixlen,
            };
            on_link(ip, iface.ip(), prefix)
        })
    })
}

#[derive(Default)]
pub(crate) struct Link {
    connections: HashMap<ConnectionId, bool>,
    pub local_streams: HashSet<String>,
    pub speed_test: bool,
    rtt_ms: f64,
    transfer_ms_per_mb: Option<f64>,
    failed: Option<Instant>,
}

impl Link {
    pub fn connected(&mut self, id: ConnectionId, local: bool) -> Vec<ConnectionId> {
        self.connections.insert(id, local);
        if self.connections.values().any(|v| *v) {
            self.connections
                .iter()
                .filter_map(|(id, lan)| (!lan).then_some(*id))
                .collect()
        } else {
            Vec::new()
        }
    }
    pub fn closed(&mut self, id: ConnectionId) {
        self.connections.remove(&id);
    }
    pub fn local(&self) -> bool {
        !self.connections.is_empty() && self.connections.values().all(|v| *v)
    }
    pub fn has_sample(&self) -> bool {
        self.rtt_ms > 0.
    }
    pub fn rtt(&mut self, elapsed: Duration) {
        let sample = elapsed.as_secs_f64() * 1000.;
        self.rtt_ms = if self.rtt_ms == 0. {
            sample
        } else {
            self.rtt_ms * 0.75 + sample * 0.25
        };
    }
    pub fn media(&mut self, elapsed: Duration, bytes: u64, success: bool) {
        if !success {
            self.failed = Some(Instant::now());
            return;
        }
        self.failed = None;
        if bytes < 16 * 1024 {
            return;
        }
        let sample = (elapsed.as_secs_f64() * 1000. - self.rtt_ms).max(0.) * 1e6 / bytes as f64;
        self.transfer_ms_per_mb = Some(
            self.transfer_ms_per_mb
                .map_or(sample, |old| old * 0.65 + sample * 0.35),
        );
    }
    fn score(&self, bytes: u64) -> u64 {
        let penalty = if self
            .failed
            .is_some_and(|t| t.elapsed() < Duration::from_secs(10))
        {
            30000.
        } else {
            0.
        };
        let transfer = self.transfer_ms_per_mb.unwrap_or(160.) * bytes as f64 / 1e6;
        ((penalty + self.rtt_ms * 2. + transfer) * 100.) as u64
    }
}
impl State {
    pub fn test_target(&self) -> Option<PeerId> {
        self.links
            .iter()
            .filter(|(peer, link)| self.peers.contains(*peer) && link.speed_test)
            .min_by_key(|(peer, link)| (!link.local(), link.score(250_000), **peer))
            .map(|(peer, _)| *peer)
    }

    pub fn local(&self, peer: &PeerId) -> bool {
        self.links.get(peer).is_some_and(Link::local)
    }
    pub fn free_path(&self, id: &str, peer: &PeerId) -> bool {
        self.links
            .get(peer)
            .is_some_and(|link| link.local() && link.local_streams.contains(id))
    }
    pub fn candidates(&self, id: &str, route: &Route) -> Vec<PeerId> {
        let bytes = route.card.body.parts.last().map_or(0, |p| p.bytes);
        let mut peers: Vec<_> = route
            .via
            .keys()
            .filter(|p| self.peers.contains(*p))
            .copied()
            .collect();
        peers.sort_by_key(|p| {
            (
                !self.free_path(id, p),
                self.links.get(p).map_or(u64::MAX, |l| l.score(bytes)),
                *p != route.owner,
                *p,
            )
        });
        peers
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_matching_local_subnet_qualifies() {
        let check = |r: &str, l: &str, p| on_link(r.parse().unwrap(), l.parse().unwrap(), p);
        assert!(check("192.168.2.35", "192.168.2.40", 24));
        assert!(!check("192.168.3.35", "192.168.2.40", 24));
        assert!(!check("10.0.0.5", "10.0.0.1", 0));
        assert!(!check("203.0.113.40", "203.0.113.41", 24));
        assert!(check("fd00::2", "fd00::3", 64));
        assert!(!check("fd00:1::2", "fd00::3", 64));
    }
    #[test]
    fn prefer_fast_paths_and_recheck_concurrent_links() {
        let mut slow = Link::default();
        let mut fast = Link::default();
        slow.rtt(Duration::from_millis(100));
        fast.rtt(Duration::from_millis(6));
        assert!(slow.score(100000) > fast.score(100000));
        fast.media(Duration::from_secs(1), 100000, false);
        assert!(slow.score(100000) < fast.score(100000));
        let a = ConnectionId::new_unchecked(1);
        let b = ConnectionId::new_unchecked(2);
        slow.connected(a, false);
        assert_eq!(slow.connected(b, true), vec![a]);
        assert!(!slow.local());
        slow.closed(a);
        assert!(slow.local());
        slow.closed(b);
        assert!(!slow.local());
    }
}
