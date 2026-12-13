use super::*;
use futures::StreamExt;
use libp2p::{
    Multiaddr, StreamProtocol, SwarmBuilder, mdns,
    request_response::{self as rr, Message, ProtocolSupport, cbor},
    swarm::{NetworkBehaviour, SwarmEvent, behaviour::toggle::Toggle},
};

// The derive emits an unreachable conversion from connection_limits' Infallible.
#[allow(unreachable_code)]
mod behaviour {
    use super::*;
    #[derive(NetworkBehaviour)]
    #[behaviour(prelude = "libp2p::swarm::derive_prelude")]
    pub(super) struct Network {
        pub(super) rpc: cbor::Behaviour<Request, Reply>,
        pub(super) discovery: Toggle<mdns::tokio::Behaviour>,
        pub(super) limits: libp2p::connection_limits::Behaviour,
    }
}
use behaviour::{Network, NetworkEvent};

pub(crate) enum Command {
    Dial(Multiaddr),
    Ask(PeerId, Request, oneshot::Sender<Reply>),
    Respond(rr::ResponseChannel<Reply>, Reply),
}

pub async fn run(
    node: Node,
    mut cmds: mpsc::Receiver<Command>,
    listen: Multiaddr,
    seeds: Vec<Multiaddr>,
    lan: bool,
) -> Result<()> {
    let discovery = if lan {
        Some(mdns::tokio::Behaviour::new(Default::default(), node.me)?)
    } else {
        None
    };
    let rpc = rr::Behaviour::with_codec(
        cbor::codec::Codec::default()
            .set_request_size_maximum(4096)
            .set_response_size_maximum((MAX + 8192) as u64),
        [(StreamProtocol::new("/ptvr/lab/1"), ProtocolSupport::Full)],
        rr::Config::default()
            .with_request_timeout(Duration::from_secs(11))
            .with_max_concurrent_streams(8),
    );
    let limits = libp2p::connection_limits::Behaviour::new(
        libp2p::connection_limits::ConnectionLimits::default()
            .with_max_established(Some(40))
            .with_max_established_per_peer(Some(2))
            .with_max_pending_incoming(Some(16)),
    );
    let mut swarm = SwarmBuilder::with_existing_identity(node.key.clone())
        .with_tokio()
        .with_tcp(
            libp2p::tcp::Config::default().nodelay(true),
            libp2p::noise::Config::new,
            libp2p::yamux::Config::default,
        )?
        .with_quic()
        .with_behaviour(|_| Network {
            rpc,
            discovery: discovery.into(),
            limits,
        })?
        .with_swarm_config(|cfg| cfg.with_idle_connection_timeout(Duration::from_secs(90)))
        .build();
    swarm.listen_on(listen)?;
    let mut redial = tokio::time::interval(Duration::from_secs(10));
    let mut tick = tokio::time::interval(Duration::from_millis(900));
    let mut pending = HashMap::new();
    let mut discovery = HashMap::new();
    ensure!(seeds.len() <= 64, "too many bootstrap addresses");
    let mut seeds = seeds;
    loop {
        tokio::select! {
            _ = redial.tick() => {
                for address in &seeds {
                    let joined = address.iter().any(|p| {
                        matches!(p, libp2p::multiaddr::Protocol::P2p(id) if swarm.is_connected(&id))
                    });
                    if !joined { let _ = swarm.dial(address.clone()); }
                }
            }
            _ = tick.tick() => {
                node.prune();
                let peers: Vec<_> = swarm.connected_peers().copied().collect();
                for peer in peers {
                    if !discovery.values().any(|&p| p == peer) {
                        let request = swarm.behaviour_mut().rpc.send_request(&peer, Request::List);
                        discovery.insert(request, peer);
                    }
                }
            }
            Some(command) = cmds.recv() => match command {
                Command::Dial(addr) => {
                    if !seeds.contains(&addr) && seeds.len() < 64 {
                        seeds.push(addr.clone());
                    }
                    let _ = swarm.dial(addr);
                }
                Command::Ask(peer, msg, tx) => {
                    if !swarm.is_connected(&peer) {
                        let _ = tx.send(Reply::Error("peer disconnected".into()));
                        continue;
                    }
                    let id = swarm.behaviour_mut().rpc.send_request(&peer, msg);
                    pending.insert(id, tx);
                }
                Command::Respond(channel, reply) => {
                    let _ = swarm.behaviour_mut().rpc.send_response(channel, reply);
                }
            },
            event = swarm.select_next_some() => match event {
                SwarmEvent::NewListenAddr { address, .. } => {
                    let addr = format!("{address}/p2p/{}", node.me);
                    eprintln!("Listening on {addr}");
                    node.lock().listeners.push(addr);
                }
                SwarmEvent::ExpiredListenAddr { address, .. } => {
                    let addr = format!("{address}/p2p/{}", node.me);
                    node.lock().listeners.retain(|a| *a != addr);
                }
                SwarmEvent::ConnectionEstablished { peer_id, .. } => {
                    node.lock().peers.insert(peer_id);
                }
                SwarmEvent::ConnectionClosed { peer_id, num_established:0, .. } => {
                    node.lock().peers.remove(&peer_id);
                }
                SwarmEvent::Behaviour(NetworkEvent::Discovery(mdns::Event::Discovered(peers))) => {
                    for (id, addr) in peers {
                        // mDNS already includes the peer ID. A second /p2p
                        // component makes the address unusable by QUIC.
                        if id != node.me && !swarm.is_connected(&id)
                            && let Ok(target) = addr.with_p2p(id)
                        {
                            let _ = swarm.dial(target);
                        }
                    }
                }
                SwarmEvent::Behaviour(NetworkEvent::Rpc(rr::Event::Message { peer, message, .. })) => match message {
                    Message::Request { request, channel, .. } => {
                        if let Ok(permit) = node.slots.clone().try_acquire_owned() {
                            let service = node.clone();
                            tokio::spawn(async move {
                                let _slot = permit;
                                let reply = service.serve(peer, request).await
                                    .unwrap_or_else(|e| Reply::Error(e.to_string()));
                                let _ = service.net.send(Command::Respond(channel, reply)).await;
                            });
                        } else {
                            let _ = swarm.behaviour_mut().rpc.send_response(channel, Reply::Error("busy".into()));
                        }
                    }
                    Message::Response { request_id, response } => {
                        if let Some(tx) = pending.remove(&request_id) {
                            let _ = tx.send(response);
                        } else if discovery.remove(&request_id) == Some(peer)
                            && let Reply::Listings(cards) = response {
                            for card in cards.into_iter().take(33) {
                                let _ = node.learn(peer, card);
                            }
                        }
                    }
                },
                SwarmEvent::Behaviour(NetworkEvent::Rpc(rr::Event::OutboundFailure { request_id, .. })) => {
                    discovery.remove(&request_id);
                    if let Some(tx) = pending.remove(&request_id) {
                        let _ = tx.send(Reply::Error("peer did not respond".into()));
                    }
                }
                _ => {}
            }
        }
    }
}
