//! One small signed still per broadcast. No viewing session or key exchange.
use super::*;
use std::process::Stdio;
use tokio::io::AsyncWriteExt;

const MAX_JPEG: usize = 64 * 1024;
const MAX_AGE: u64 = 300;

impl Thumbnail {
    pub(crate) fn fresh(&self) -> bool {
        (now().saturating_sub(MAX_AGE - 1)..=now() + 10).contains(&self.proof.body.captured)
    }
    fn validate(&self, id: &str, owner: PeerId) -> Result<()> {
        ensure!(
            self.proof.body.stream == id
                && self.fresh()
                && self.jpeg.len() <= MAX_JPEG
                && self.jpeg.starts_with(&[0xff, 0xd8])
                && self.proof.body.digest == hash(&self.jpeg)
                && self.proof.verify()? == owner,
            "invalid preview"
        );
        Ok(())
    }
}

async fn jpeg(init: Vec<u8>, segment: Vec<u8>) -> Result<Vec<u8>> {
    let mut cmd = tokio::process::Command::new("ffmpeg");
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    let mut child=cmd.kill_on_drop(true).stdin(Stdio::piped()).stdout(Stdio::piped())
        .stderr(Stdio::null()).args(["-nostdin","-v","error","-protocol_whitelist","pipe",
            "-threads","1","-f","mov","-i","pipe:0","-map","0:v:0","-an","-frames:v","1",
            "-vf","scale=320:180:force_original_aspect_ratio=decrease,pad=320:180:(ow-iw)/2:(oh-ih)/2,setsar=1",
            "-threads","1","-c:v","mjpeg","-q:v","5","-f","image2pipe","pipe:1"]).spawn()?;
    let mut input = child.stdin.take().context("missing pipe")?;
    let (_, result) = tokio::join!(
        async move {
            // The decoder may exit as soon as it has read one keyframe.
            if input.write_all(&init).await.is_ok() {
                let _ = input.write_all(&segment).await;
            }
        },
        child.wait_with_output()
    );
    let output = result?;
    ensure!(
        output.status.success() && !output.stdout.is_empty() && output.stdout.len() <= MAX_JPEG,
        "preview unavailable"
    );
    Ok(output.stdout)
}

impl Engine {
    pub(crate) fn make_preview(self: &Node, id: String, init: Vec<u8>, segment: Vec<u8>) {
        let node = self.clone();
        let captured = now();
        tokio::spawn(async move {
            let Ok(Ok(jpeg)) =
                tokio::time::timeout(Duration::from_secs(6), jpeg(init, segment)).await
            else {
                return;
            };
            let Ok(proof) = Signed::sign(
                &node.key,
                Preview {
                    stream: id.clone(),
                    captured,
                    digest: hash(&jpeg),
                },
            ) else {
                return;
            };
            let mut s = node.lock();
            if s.capture.as_ref().is_some_and(|c| c.id == id) {
                s.previews.insert(id, Thumbnail { proof, jpeg });
            }
        });
    }

    // Local searches and forwarded requests share the same retry and
    // concurrency bounds. Do not let idle previews occupy every media slot.
    fn preview_slot(&self, id: &str) -> Option<tokio::sync::OwnedSemaphorePermit> {
        let slot = self.preview_slots.clone().try_acquire_owned().ok()?;
        let mut state = self.lock();
        if !state.routes.contains_key(id)
            || state
                .previews
                .get(id)
                .is_some_and(|t| t.proof.body.captured + 60 > now())
            || state
                .preview_attempts
                .get(id)
                .is_some_and(|t| t.elapsed() < Duration::from_secs(10))
        {
            return None;
        }
        state.preview_attempts.insert(id.to_owned(), Instant::now());
        Some(slot)
    }

    pub(crate) fn queue_preview(self: &Node, id: &str) {
        let Some(slot) = self.preview_slot(id) else {
            return;
        };
        let node = self.clone();
        let id = id.to_owned();
        tokio::spawn(async move {
            let _slot = slot;
            let _ = node.fetch_preview(&id, false).await;
        });
    }

    pub(crate) async fn peer_preview(&self, id: &str, peer: PeerId) -> Result<Thumbnail> {
        ensure!(id.len() == 64, "invalid stream");
        {
            let s = self.lock();
            if s.publishing
                .as_ref()
                .is_some_and(|p| p.card.id() == id && !p.card.body.stopped)
            {
                return s
                    .previews
                    .get(id)
                    .filter(|t| t.fresh())
                    .cloned()
                    .context("waiting for first frame");
            }
            let (_, owner, routes) = s.sources(id)?;
            ensure!(
                s.relay && peer != owner && routes.contains(&owner),
                "preview unavailable"
            );
        }
        if let Some(_slot) = self.preview_slot(id) {
            return self.fetch_preview(id, true).await;
        }
        let s = self.lock();
        ensure!(s.relay, "relay paused");
        s.previews
            .get(id)
            .filter(|t| t.fresh())
            .cloned()
            .context("waiting for preview")
    }

    async fn fetch_preview(&self, id: &str, forwarding: bool) -> Result<Thumbnail> {
        let (_, owner, mut routes) = self.sources(id)?;
        if forwarding {
            routes.retain(|p| *p == owner);
        }
        for peer in routes.into_iter().take(2) {
            let Ok(Reply::Thumbnail(t)) = self.ask(peer, Request::Thumbnail(id.to_owned())).await
            else {
                continue;
            };
            if t.validate(id, owner).is_err() {
                continue;
            }
            let mut s = self.lock();
            ensure!(!forwarding || s.relay, "relay paused");
            ensure!(
                s.routes.get(id).is_some_and(|r| !r.card.body.stopped),
                "stream ended"
            );
            if let Some(newer) = s
                .previews
                .get(id)
                .filter(|v| v.proof.body.captured >= t.proof.body.captured)
            {
                return Ok(newer.clone());
            }
            if s.previews.len() >= 64 && !s.previews.contains_key(id) {
                let oldest = s
                    .previews
                    .iter()
                    .filter(|(key, _)| {
                        !s.capture
                            .as_ref()
                            .is_some_and(|c| c.id.as_str() == key.as_str())
                    })
                    .min_by_key(|(_, t)| t.proof.body.captured)
                    .map(|(k, _)| k.clone());
                if let Some(key) = oldest {
                    s.previews.remove(&key);
                }
            }
            s.previews.insert(id.to_owned(), t.clone());
            return Ok(t);
        }
        bail!("preview unavailable")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bind_still_to_time_stream_and_publisher() {
        let key = Keypair::generate_ed25519();
        let jpeg = vec![0xff, 0xd8, 0xff, 0xd9];
        let owner = key.public().to_peer_id();
        let make = |captured| Thumbnail {
            proof: Signed::sign(
                &key,
                Preview {
                    stream: "live".into(),
                    captured,
                    digest: hash(&jpeg),
                },
            )
            .unwrap(),
            jpeg: jpeg.clone(),
        };
        let mut image = make(now());
        assert!(image.validate("live", owner).is_ok());
        assert!(image.validate("other", owner).is_err());
        assert!(image.validate("live", PeerId::random()).is_err());
        assert!(make(now() - 300).validate("live", owner).is_err());
        image.jpeg[3] = 0;
        assert!(image.validate("live", owner).is_err());
    }
}
