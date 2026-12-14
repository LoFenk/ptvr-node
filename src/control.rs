use super::*;
use axum::{
    Json, Router,
    extract::{Path, State as App},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Action {
    Status,
    SpeedTest {
        peer: Option<String>,
        #[serde(default)]
        lan_only: bool,
    },
    Shutdown {
        #[serde(default)]
        if_idle: bool,
    },
    Add {
        addr: String,
    },
    Relay {
        enabled: bool,
    },
    Nick {
        name: String,
    },
    Search {
        #[serde(default)]
        q: String,
        #[serde(default)]
        tag: String,
        projection: Option<u16>,
        #[serde(default)]
        thumbnails: bool,
        #[serde(default)]
        known_previews: HashMap<String, u64>,
    },
    Manifest {
        id: String,
    },
    Start {
        source: capture::Start,
    },
    Stop {
        capture: Option<String>,
    },
    Watch {
        id: String,
        max: u64,
    },
    Playback,
    Close {
        #[serde(default)]
        session: Option<String>,
    },
    Balance {
        peer: Option<String>,
    },
    Allocate {
        publisher: String,
        to: String,
        total: u64,
    },
    Limits {
        upload: Option<u64>,
        monthly: Option<u64>,
    },
}
impl Engine {
    fn playback_info(&self, id: &str, token: &str, info: &Info) -> Value {
        json!({"id":id, "session":hash(token.as_bytes()),
            "playlist":format!("http://127.0.0.1:{}/v/{token}/live.m3u8", self.port),
            "title":info.title, "projection":info.projection,"layout":info.layout})
    }
    pub async fn action(self: &Arc<Self>, action: Action) -> Result<Value> {
        Ok(match action {
            Action::SpeedTest { peer, lan_only } => {
                self.speed_test(peer.map(|p| p.parse()).transpose()?, lan_only)
                    .await?
            }
            Action::Status => {
                let s = self.lock();
                let db = self.db();
                let (up, down) = db.usage()?;
                db.sync_income(self.me, db.income(&self.me.to_string())?)?;
                let credit = db.wallet(self.trial, None)?;
                let local_peers = s
                    .peers
                    .iter()
                    .filter(|p| s.local(p))
                    .map(ToString::to_string)
                    .collect::<Vec<_>>();
                let live = s.publishing.as_ref().filter(|p| !p.card.body.stopped);
                json!({"version":1,"wallet":self.me.to_string(),"nickname":db.nick()?,"addresses":s.listeners,"peers":s.peers.iter().map(|p|p.to_string()).collect::<Vec<_>>(),
     "credit_bytes":credit,"lan_peers":local_peers,"viewing_lan":s.viewing.as_ref().map(|w|w.lan_only),
     "speed_test_peer":s.test_target().map(|p|p.to_string()),
     "sent_total":s.served,"received_total":s.received,"lan_uploaded":s.lan_up,"lan_downloaded":s.lan_down,
     "relay":s.relay,"uploaded":up,"downloaded":down,"cached":s.cache.iter().map(|p|p.2.len()).sum::<usize>(),"cache_hits":s.hits,"relayed":s.relayed,"upload_bytes_per_second":s.up_limit,"monthly_bytes":s.month_limit,
     "capture":s.capture.is_some(),"capture_id":s.capture.as_ref().map(|c|&c.id),"broadcast":live.map(|p|p.card.id()),
     "broadcast_projection":live.map(|p|p.card.body.info.projection),"broadcast_layout":live.map(|p|&p.card.body.info.layout),"capture_error":s.capture_error,"viewing":s.viewing.as_ref().map(|w|w.id.clone()),"playback_id":s.viewing.as_ref().map(|w|hash(w.token.as_bytes())),"remaining":s.viewing.as_ref().map(|w|w.remaining),
     "ledger":"publisher-local experimental bytes","test_credit":self.trial,"listings":s.routes.values().filter(|r|!r.card.body.stopped).count()})
            }
            Action::Shutdown { if_idle } => {
                {
                    let mut s = self.lock();
                    // A terminal or another window may have opened a new
                    // session since the closing desktop released its own.
                    if if_idle && (s.relay || s.capture.is_some() || s.viewing.is_some()) {
                        return Ok(json!({"stopping":false}));
                    }
                    s.viewing = None;
                    s.shutting_down = true;
                }
                self.stop_capture(None).await?;
                self.stop.notify_one();
                json!({"stopping":true})
            }
            Action::Add { addr } => {
                ensure!(addr.len() <= 512, "bad address");
                let address = addr.parse::<libp2p::Multiaddr>()?;
                ensure!(
                    matches!(address.iter().last(),Some(libp2p::multiaddr::Protocol::P2p(p)) if p!=self.me),
                    "address requires remote /p2p/ID"
                );
                self.net
                    .try_send(mesh::Command::Dial(address))
                    .map_err(|_| anyhow::anyhow!("busy"))?;
                if !addr.starts_with("/ip4/127.") && !addr.starts_with("/ip6/::1/") {
                    self.db().remember(&addr)?;
                }
                json!({"dialing":addr})
            }
            Action::Relay { enabled } => {
                let mut s = self.lock();
                ensure!(!s.shutting_down, "node is stopping");
                s.relay = enabled;
                if !enabled {
                    s.cache.clear();
                }
                json!({"relay":enabled})
            }
            Action::Limits { upload, monthly } => {
                let mut s = self.lock();
                if let Some(rate) = upload {
                    ensure!(rate > 0, "invalid upload rate");
                    s.up_limit = rate;
                }
                if let Some(n) = monthly {
                    s.month_limit = n;
                }
                json!({"upload_bytes_per_second":s.up_limit,"monthly_bytes":s.month_limit})
            }
            Action::Nick { name } => {
                self.db().set_nick(&name)?;
                json!({"nickname":name})
            }
            Action::Search {
                q,
                tag,
                projection,
                thumbnails,
                known_previews,
            } => {
                use base64::{Engine as _, engine::general_purpose::STANDARD};
                let s = self.lock();
                let ids = self.db().search(&q, &tag)?;
                let mut needs = Vec::new();
                let rows=ids.iter().filter_map(|id| {
                    let r=s.routes.get(id)?;
                    let b=&r.card.body;
                    if b.stopped || b.issued+45<now() || projection.is_some_and(|p|p!=b.info.projection){return None;}
                    let routes=s.candidates(id,r);
                    let best=routes.first()?;
                    let mut row=json!({"id":id,"publisher":r.owner.to_string(),"nickname":b.nickname,
                        "title":b.info.title,"description":b.info.description,"tags":b.info.tags,
                        "projection":b.info.projection,"layout":b.info.layout,"segments":b.parts.len(),
                        "routes":routes.len(),"test_credit":b.test_credit,
                        "lan":s.free_path(id,best),"preferred_peer":best.to_string()});
                    if thumbnails {
                        if let Some(t)=s.previews.get(id).filter(|t|t.fresh()){
                            let captured=t.proof.body.captured;
                            if known_previews.get(id)!=Some(&captured) {
                                row["thumbnail"]=Value::String(STANDARD.encode(&t.jpeg));
                            }
                            row["captured"]=json!(captured);
                        }
                        needs.push(id);
                    }
                    Some(row)
                }).take(50).collect::<Vec<_>>();
                drop(s);
                for id in needs {
                    self.queue_preview(id);
                }
                json!({"streams":rows})
            }
            Action::Manifest { id } => {
                let (card, _, _) = self.sources(&id)?;
                card.export()?
            }
            Action::Start { source } => self.start(source)?,
            Action::Stop { capture } => {
                let stopped = self.stop_capture(capture.as_deref()).await?;
                ensure!(stopped || capture.is_some(), "not capturing");
                json!({"stopped":stopped})
            }
            Action::Balance { peer } => {
                if let Some(peer) = peer {
                    let Reply::Balance(balance) = self
                        .ask(peer.parse()?, Request::Balance(self.me.to_string()))
                        .await?
                    else {
                        bail!("balance unavailable")
                    };
                    json!({"publisher":peer,"test_bytes":balance})
                } else {
                    let db = self.db();
                    db.sync_income(self.me, db.income(&self.me.to_string())?)?;
                    json!({"publisher":self.me.to_string(),"test_bytes":db.wallet(self.trial,None)?,"earned":db.earned(&self.me.to_string())?})
                }
            }
            Action::Allocate {
                publisher,
                to,
                total,
            } => {
                let recipient = to.parse::<PeerId>()?;
                ensure!(
                    recipient != self.me && total > 0,
                    "choose another wallet and positive total"
                );
                let order = Signed::sign(
                    &self.key,
                    Allocation {
                        publisher: publisher.clone(),
                        to: recipient.to_string(),
                        total,
                        expires: now() + 30,
                    },
                )?;
                let Reply::Allocated {
                    total: applied,
                    remaining,
                } = self
                    .ask(publisher.parse()?, Request::Allocate(order))
                    .await?
                else {
                    bail!("allocation unavailable")
                };
                ensure!(applied == total, "unexpected allocation total");
                json!({"publisher":publisher, "to":to, "allocated_total":total, "test_bytes":remaining})
            }
            Action::Watch { id, max } => {
                // The selection and the directory may be several seconds apart.
                // A zero limit means the user selected a free path. Never replace
                // an existing session if the new route is no longer eligible.
                let mut state = self.lock();
                ensure!(!state.shutting_down, "node is stopping");
                let (card, _, peers) = state.sources(&id)?;
                let lan_only = state.free_path(&id, &peers[0]);
                ensure!(
                    max > 0 || lan_only,
                    "Free LAN route unavailable. Refresh and select the broadcast again."
                );
                let t = token();
                let playback = self.playback_info(&id, &t, &card.body.info);
                state.viewing = Some(Viewing {
                    id: id.clone(),
                    token: t,
                    remaining: max,
                    lan_only,
                    last: Instant::now(),
                    clear: HashMap::new(),
                });
                playback
            }
            Action::Playback => {
                let state = self.lock();
                let viewing = state.viewing.as_ref().context("no active playback")?;
                let route = state
                    .routes
                    .get(&viewing.id)
                    .context("stream unavailable")?;
                self.playback_info(&viewing.id, &viewing.token, &route.card.body.info)
            }
            Action::Close { session } => {
                let mut state = self.lock();
                let matches = session.is_none_or(|key| {
                    state
                        .viewing
                        .as_ref()
                        .is_some_and(|w| hash(w.token.as_bytes()) == key)
                });
                if matches {
                    state.viewing = None;
                }
                json!({"closed":matches})
            }
        })
    }
}
async fn command(App(node): App<Node>, headers: HeaderMap, Json(op): Json<Action>) -> Response {
    let auth = headers
        .get("authorization")
        .map(|v| v.as_bytes())
        .unwrap_or_default();
    let expect = format!("Bearer {}", node.api_token);
    if headers.contains_key("origin") || !bool::from(expect.as_bytes().ct_eq(auth)) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match node.action(op).await {
        Ok(info) => Json(info).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":e.to_string()})),
        )
            .into_response(),
    }
}
async fn video(App(node): App<Node>, Path((token, resource)): Path<(String, String)>) -> Response {
    match content(node, &token, &resource).await {
        Ok((kind, body)) => (
            [
                ("content-type", kind),
                ("cache-control", "no-store"),
                ("referrer-policy", "no-referrer"),
                ("x-content-type-options", "nosniff"),
                ("cross-origin-resource-policy", "same-origin"),
                (
                    "content-security-policy",
                    "default-src 'none'; frame-ancestors 'none'",
                ),
            ],
            body,
        )
            .into_response(),
        Err(e) => {
            let reason = match e.to_string().as_str() {
                "insufficient credit" | "insufficient test credit" => "credit",
                "session spend limit" => "limit",
                msg if msg.starts_with("LAN path unavailable") => "lan-lost",
                _ => "unavailable",
            };
            (StatusCode::GONE, [("x-ptvr-reason", reason)], e.to_string()).into_response()
        }
    }
}
async fn content(node: Node, t: &str, name: &str) -> Result<(&'static str, Vec<u8>)> {
    let id = {
        let mut s = node.lock();
        let w = s
            .viewing
            .as_mut()
            .filter(|w| w.token == t)
            .context("closed")?;
        w.last = Instant::now();
        w.id.clone()
    };
    let (card, _, _) = node.sources(&id)?;
    let b = card.body;
    match name {
        "live.m3u8" => {
            let mut out = format!(
                "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:{}\n#EXT-X-INDEPENDENT-SEGMENTS\n#EXT-X-MAP:URI=\"init.mp4\"\n",
                b.parts.first().context("waiting for stream")?.seq
            );
            for p in b.parts {
                out += &format!("#EXTINF:2.000,\n{}.m4s\n", p.seq);
            }
            Ok(("application/vnd.apple.mpegurl", out.into_bytes()))
        }
        "init.mp4" => Ok(("video/mp4", node.play(t, 0).await?)),
        _ => {
            let n = name
                .strip_suffix(".m4s")
                .context("unknown resource")?
                .parse::<u64>()?;
            Ok(("video/iso.segment", node.play(t, n).await?))
        }
    }
}
async fn end(App(node): App<Node>, Path(t): Path<String>) -> StatusCode {
    let mut state = node.lock();
    if state.viewing.as_ref().is_some_and(|w| w.token == t) {
        state.viewing = None;
    }
    StatusCode::NO_CONTENT
}
pub async fn server(node: Node, listener: tokio::net::TcpListener) -> Result<()> {
    let api = Router::new()
        .route("/api", post(command))
        .route("/v/{token}/end", post(end))
        .route("/v/{token}/{resource}", get(video))
        .layer(axum::extract::DefaultBodyLimit::max(16384))
        .with_state(node);
    axum::serve(listener, api).await?;
    Ok(())
}
