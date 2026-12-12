use super::*;
use std::process::Stdio;
use tokio::process::Command;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, clap::Args)]
pub struct Start {
    #[arg(long)]
    pub title: String,
    #[arg(long, default_value = "")]
    pub description: String,
    #[arg(long = "tag")]
    pub tags: Vec<String>,
    #[arg(long, default_value_t = 360)]
    pub projection: u16,
    #[arg(long, default_value = "mono")]
    pub layout: String,
    #[arg(long,conflicts_with_all=["file","camera"])]
    pub test_pattern: bool,
    #[arg(long, conflicts_with = "camera")]
    pub file: Option<PathBuf>,
    #[arg(long)]
    pub camera: Option<String>,
    #[arg(long)]
    pub mic: Option<String>,
    #[arg(long, default_value_t = 1920)]
    pub width: u32,
    #[arg(long, default_value_t = 12)]
    pub mbps: u32,
    #[arg(long, default_value = "auto")]
    pub encoder: String,
    #[arg(long)]
    pub confirm_live: bool,
}
pub fn devices() -> Result<Value> {
    #[cfg(target_os = "linux")]
    {
        let paths = std::fs::read_dir("/dev")?
            .flatten()
            .filter(|d| d.file_name().to_string_lossy().starts_with("video"))
            .map(|e| e.path())
            .collect::<Vec<_>>();
        return Ok(json!({"cameras":paths,"audio":"ALSA device names, e.g. default"}));
    }
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        let format = if cfg!(target_os = "macos") {
            "avfoundation"
        } else {
            "dshow"
        };
        let out = std::process::Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-hide_banner",
                "-f",
                format,
                "-list_devices",
                "true",
                "-i",
                if cfg!(target_os = "macos") {
                    ""
                } else {
                    "dummy"
                },
            ])
            .output()?;
        Ok(json!({"devices":String::from_utf8_lossy(&out.stderr)}))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    bail!("capture unavailable")
}

fn prepare(a: &Start) -> Result<(Info, Command)> {
    ensure!(
        a.confirm_live,
        "all streams are public, supply --confirm-live"
    );
    ensure!(
        [960, 1280, 1920, 2560, 3840].contains(&a.width) && (1..=20).contains(&a.mbps),
        "invalid width or rate"
    );
    ensure!(
        usize::from(a.test_pattern)
            + usize::from(a.camera.is_some())
            + usize::from(a.file.is_some())
            == 1,
        "choose exactly one capture source"
    );
    ensure!(
        a.mic.is_none() || a.camera.is_some(),
        "--mic requires a camera"
    );
    let mut tags = a
        .tags
        .iter()
        .map(|t| t.trim().to_lowercase())
        .collect::<Vec<_>>();
    tags.sort();
    tags.dedup();
    let info = Info {
        title: a.title.clone(),
        description: a.description.clone(),
        tags,
        projection: a.projection,
        layout: a.layout.clone(),
    };
    info.check()?;
    let h = if a.projection == 180 && a.layout == "mono" {
        a.width
    } else {
        a.width / 2
    };
    ensure!(h <= 1920, "mono 180 needs --width 1920 or smaller");
    let mut cmd = Command::new("ffmpeg");
    cmd.kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .args(["-nostdin", "-hide_banner", "-loglevel", "error"]);
    if a.test_pattern {
        let video = if a.layout == "sbs-lr" {
            format!("testsrc2=size={h}x{h}:rate=30,split[l][r];[l][r]hstack")
        } else {
            format!("testsrc2=size={}x{h}:rate=30", a.width)
        };
        cmd.args([
            "-re",
            "-f",
            "lavfi",
            "-i",
            &video,
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
        ]);
    } else if let Some(file) = &a.file {
        ensure!(file.is_file(), "select a local video");
        cmd.args([
            "-re",
            "-stream_loop",
            "-1",
            "-protocol_whitelist",
            "file",
            "-f",
            "mov",
            "-i",
        ])
        .arg(file.canonicalize()?);
    } else {
        let cam = a
            .camera
            .as_ref()
            .context("choose --camera, --file or --test-pattern")?;
        words(cam, 200)?;
        ensure!(!cam.trim().is_empty(), "camera required");
        if let Some(m) = &a.mic {
            words(m, 200)?;
            ensure!(!m.trim().is_empty(), "empty microphone ID");
        }
        if cfg!(any(target_os = "macos", target_os = "windows")) {
            ensure!(
                !cam.contains(':') && !a.mic.as_deref().is_some_and(|m| m.contains(':')),
                "device ID cannot contain the input separator"
            );
        }
        if cfg!(target_os = "macos") {
            cmd.args([
                "-f",
                "avfoundation",
                "-framerate",
                "30",
                "-i",
                &format!("{}:{}", cam, a.mic.as_deref().unwrap_or("none")),
            ]);
        } else if cfg!(target_os = "windows") {
            let src = match &a.mic {
                Some(m) => format!("video={cam}:audio={m}"),
                None => format!("video={cam}"),
            };
            cmd.args(["-f", "dshow", "-i", &src]);
        } else {
            ensure!(
                cam.starts_with("/dev/video")
                    && cam.len() > 10
                    && cam[10..].bytes().all(|b| b.is_ascii_digit()),
                "expected /dev/videoN"
            );
            cmd.args(["-f", "v4l2", "-i", cam]);
            if let Some(m) = &a.mic {
                cmd.args(["-f", "alsa", "-i", m]);
            }
        }
    }
    let encoder = match a.encoder.as_str() {
        "auto" if cfg!(target_os = "macos") && !a.test_pattern => "h264_videotoolbox",
        "auto" | "software" => "libx264",
        "videotoolbox" => "h264_videotoolbox",
        "nvenc" => "h264_nvenc",
        "qsv" => "h264_qsv",
        _ => bail!("unknown encoder"),
    };
    cmd.args([
        "-map",
        "0:v:0",
        "-map",
        if a.test_pattern || (cfg!(target_os = "linux") && a.mic.is_some() && a.file.is_none()) {
            "1:a:0"
        } else {
            "0:a:0?"
        },
        "-vf",
        &format!("fps=30,scale={}:{h},setsar=1", a.width),
        "-c:v",
        encoder,
        "-pix_fmt",
        "yuv420p",
    ]);
    if encoder == "libx264" {
        cmd.args([
            "-preset",
            "veryfast",
            "-sc_threshold",
            "0",
            "-flags",
            "+cgop",
        ]);
    }
    let rate = format!("{}k", a.mbps * 1000 - 128);
    cmd.args([
        "-b:v",
        &rate,
        "-maxrate",
        &rate,
        "-bufsize",
        &format!("{}M", 2 * a.mbps),
        "-g",
        "60",
        "-force_key_frames",
        "expr:gte(t,n_forced*2)",
        "-c:a",
        "aac",
        "-ar",
        "48000",
        "-ac",
        "2",
        "-b:a",
        "128k",
        "-f",
        "hls",
        "-hls_time",
        "2",
        "-hls_segment_type",
        "fmp4",
        "-hls_list_size",
        "5",
        "-hls_flags",
        "delete_segments+independent_segments+temp_file",
        "-start_number",
        "1",
        "-hls_segment_filename",
        "seg%d.m4s",
        "live.m3u8",
    ]);
    Ok((info, cmd))
}
pub(crate) struct Running {
    pub id: String,
    stop: Option<oneshot::Sender<()>>,
    done: tokio::sync::watch::Receiver<bool>,
}

impl Engine {
    fn end_publication(&self, state: &mut State) {
        if let Some(p) = state.publishing.as_mut().filter(|p| !p.card.body.stopped) {
            p.packets.clear();
            let mut end = p.card.body.clone();
            end.issued = now();
            end.revision += 1;
            end.stopped = true;
            match Signed::sign(&self.key, end) {
                Ok(signed) => p.card = signed,
                Err(_) => state.publishing = None,
            }
        }
    }

    pub(crate) async fn stop_capture(&self) -> Result<bool> {
        let mut done = {
            let mut s = self.lock();
            let Some(running) = s.capture.as_mut() else {
                return Ok(false);
            };
            let done = running.done.clone();
            if let Some(tx) = running.stop.take() {
                let _ = tx.send(());
            }
            self.end_publication(&mut s);
            done
        };
        tokio::time::timeout(Duration::from_secs(5), done.wait_for(|finished| *finished))
            .await
            .context("timeout waiting for FFmpeg shutdown")??;
        Ok(true)
    }

    pub fn start(self: &Arc<Self>, a: Start) -> Result<Value> {
        ensure!(!cfg!(target_os = "android"), "viewer-only build");
        let (info, mut cmd) = prepare(&a)?;
        let nickname = self.db().nick()?;
        let (tx, mut rx) = oneshot::channel();
        let (finished, done) = tokio::sync::watch::channel(false);
        let dir = tempfile::tempdir_in(&self.home)?;
        let session = hex::encode(random::<16>());
        let id = hash(
            &[
                self.key.public().encode_protobuf().as_slice(),
                session.as_bytes(),
            ]
            .concat(),
        );
        let mut s = self.lock();
        ensure!(
            !s.shutting_down && s.capture.is_none(),
            "node is stopping or already broadcasting"
        );
        let mut child = cmd
            .current_dir(dir.path())
            .spawn()
            .context("FFmpeg could not start")?;
        s.capture = Some(Running {
            id: id.clone(),
            stop: Some(tx),
            done,
        });
        s.capture_error = None;
        s.publishing = None;
        drop(s);
        let node = self.clone();
        let stream = id.clone();
        tokio::spawn(async move {
            let result: Result<()> = async {
                let mut next = 1u64;
                let mut timer = tokio::time::interval(Duration::from_millis(150));
                let mut deadline = Instant::now() + Duration::from_secs(20);
                loop {
                    tokio::select! {
                        biased;
                        _ = &mut rx => break,
                        status = child.wait() => bail!("FFmpeg stopped ({}), check input and encoder", status?),
                        _ = timer.tick() => {}
                    }
                    ensure!(Instant::now() < deadline, "capture stalled");
                    let file = dir.path().join(format!("seg{next}.m4s"));
                    if !file.is_file() { continue }
                    ensure!(file.metadata()?.len() <= MAX as u64, "fragment too large");
                    let packet = Stored::new(&stream,next,std::fs::read(file)?)?;
                    let mut s = node.lock();
                    // Stop may have run while the fragment was being encrypted.
                    if !s.capture.as_ref().is_some_and(|c|c.stop.is_some()) { break }
                    if next == 1 {
                        let init = Stored::new(&stream,0,std::fs::read(dir.path().join("init.mp4"))?)?;
                        let card = Signed::sign(&node.key,Live {
                            session:session.clone(), info:info.clone(), nickname:nickname.clone(),
                            issued:now(), revision:0, init:init.meta.clone(),
                            parts:vec![], stopped:false, test_credit:node.trial
                        })?;
                        s.publishing = Some(Published {card,packets:VecDeque::from([init])});
                    }
                    let p = s.publishing.as_mut().context("session gone")?;
                    let mut body = p.card.body.clone();
                    body.revision += 1;
                    body.issued = now();
                    body.parts.push(packet.meta.clone());
                    if body.parts.len() > PARTS { body.parts.remove(0); }
                    if p.packets.len() >= 12 { p.packets.remove(1); }
                    p.packets.push_back(packet);
                    p.card = Signed::sign(&node.key, body)?;
                    next += 1;
                    deadline = Instant::now() + Duration::from_secs(10);
                }
                Ok(())
            }.await;
            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill().await;
            }
            drop(dir);
            let mut s = node.lock();
            node.end_publication(&mut s);
            s.capture = None;
            s.capture_error = result.err().map(|e| e.to_string());
            let _ = finished.send(true);
        });
        Ok(json!({"id":id,"state":"starting","visibility":"public"}))
    }
}
