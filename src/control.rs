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
    Shutdown,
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
    },
    Manifest {
        id: String,
    },
    Start {
        source: capture::Start,
    },
    Stop,
    Watch {
        id: String,
        max: u64,
    },
    Close,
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
    pub async fn action(self: &Arc<Self>, action: Action) -> Result<Value> {
        Ok(match action {
            Action::Status => {
                let s = self.lock();
                let db = self.db();
                let (up, down) = db.usage()?;
                let live = s.publishing.as_ref().filter(|p| !p.card.body.stopped);
                json!({"version":1,"wallet":self.me.to_string(),"nickname":db.nick()?,"addresses":s.listeners,"peers":s.peers.iter().map(|p|p.to_string()).collect::<Vec<_>>(),
     "relay":s.relay,"uploaded":up,"downloaded":down,"cached":s.cache.iter().map(|p|p.2.len()).sum::<usize>(),"cache_hits":s.hits,"relayed":s.relayed,"upload_bytes_per_second":s.up_limit,"monthly_bytes":s.month_limit,
     "capture":s.capture.is_some(),"capture_id":s.capture.as_ref().map(|c|&c.id),"broadcast":live.map(|p|p.card.id()),"capture_error":s.capture_error,"viewing":s.viewing.as_ref().map(|w|w.id.clone()),"remaining":s.viewing.as_ref().map(|w|w.remaining),
     "ledger":"publisher-local experimental bytes","test_credit":self.trial,"listings":s.routes.values().filter(|r|!r.card.body.stopped).count()})
            }
            Action::Shutdown => {
                {
                    let mut s = self.lock();
                    s.viewing = None;
                    s.shutting_down = true;
                }
                self.stop_capture().await?;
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
                json!({"dialing":addr})
            }
            Action::Relay { enabled } => {
                let mut s = self.lock();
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
            Action::Search { q, tag, projection } => {
                let s = self.lock();
                let ids = self.db().search(&q, &tag)?;
                let rows=ids.iter().filter_map(|id|{
     let r=s.routes.get(id)?;let b=&r.card.body;
     if b.stopped || b.issued+45<now() || projection.is_some_and(|p|p!=b.info.projection)||!r.via.keys().any(|peer|s.peers.contains(peer)){return None}
     Some(json!({"id":id,"publisher":r.owner.to_string(),"nickname":b.nickname,"title":b.info.title,"description":b.info.description,"tags":b.info.tags,
      "projection":b.info.projection,"layout":b.info.layout,"segments":b.parts.len(),"routes":r.via.len(),"test_credit":b.test_credit}))
    }).take(50).collect::<Vec<_>>();
                json!({"streams":rows})
            }
            Action::Manifest { id } => {
                let (card, _, _) = self.sources(&id)?;
                card.export()?
            }
            Action::Start { source } => self.start(source)?,
            Action::Stop => {
                ensure!(self.stop_capture().await?, "not capturing");
                json!({"stopped":true})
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
                    json!({"publisher":self.me.to_string(),"test_bytes":db.balance(&self.me.to_string(),self.trial)?,"earned":db.earned(&self.me.to_string())?})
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
                ensure!(max > 0, "positive spend limit required");
                let (card, _, _) = self.sources(&id)?;
                let t = token();
                let base = format!("http://127.0.0.1:{}/v/{t}", self.port);
                self.lock().viewing = Some(Viewing {
                    id: id.clone(),
                    token: t,
                    remaining: max,
                    last: Instant::now(),
                    clear: HashMap::new(),
                    paid: HashMap::new(),
                });
                json!({"id":id,"player":format!("{base}/player"),"playlist":format!("{base}/live.m3u8"),"projection":card.body.info.projection,"layout":card.body.info.layout})
            }
            Action::Close => {
                self.lock().viewing = None;
                json!({"closed":true})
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
    match content(node,&token,&resource).await{
  Ok((kind,body))=> ([
    ("content-type",kind),("cache-control","no-store"),("referrer-policy","no-referrer"),("x-content-type-options","nosniff"),("cross-origin-resource-policy","same-origin"),("content-security-policy","default-src 'none'; script-src 'self'; style-src 'unsafe-inline'; connect-src 'self'; media-src 'self' blob:; frame-ancestors 'none'")
   ],body).into_response(),
  Err(e)=>(StatusCode::GONE,e.to_string()).into_response()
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
        "hls.js" => Ok((
            "text/javascript",
            include_bytes!("../vendor/hls/hls.light.min.js").to_vec(),
        )),
        "player.js" => Ok(("text/javascript", include_bytes!("player.js").to_vec())),
        "player" => Ok((
            "text/html; charset=utf-8",
            include_str!("player.html")
                .replace("PROJECTION_DEGREES", &b.info.projection.to_string())
                .replace(
                    "STEREO_FLAG",
                    if b.info.layout == "mono" {
                        "false"
                    } else {
                        "true"
                    },
                )
                .into_bytes(),
        )),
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
