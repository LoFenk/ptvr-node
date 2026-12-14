use super::*;
use std::process::Stdio;
use tokio::process::Command;

mod detect;

// CLI-only marker. Resolve it to a supported wire projection before submitting
// the command, including when attached to a node from a previous build.
const AUTO: u16 = u16::MAX;
fn requested_projection(value: &str) -> Result<u16, String> {
    if value == "auto" {
        Ok(AUTO)
    } else {
        projection(value)
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, clap::Args)]
pub struct Start {
    #[arg(long)]
    pub title: String,
    #[arg(long, default_value = "")]
    pub description: String,
    #[arg(long = "tag")]
    pub tags: Vec<String>,
    /// Auto-detect cameras. Files and test patterns default to 360. Override with flat, 180 or 360.
    #[arg(long, default_value = "auto",value_parser=requested_projection)]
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
pub fn projection(s: &str) -> Result<u16, String> {
    match s {
        "flat" | "0" => Ok(0),
        "180" => Ok(180),
        "360" => Ok(360),
        _ => Err("choose flat, 180 or 360".into()),
    }
}

// AVFoundation mixes screen-capture entries and cameras in the video list.
// Only present camera candidates. Never silently fall back to screen capture.
#[cfg(any(test, target_os = "macos", target_os = "windows"))]
fn video_inputs(list: &str, mac: bool) -> Vec<Value> {
    let mut video = false;
    let mut cameras = Vec::new();
    for line in list.lines() {
        let Some((_, details)) = line.split_once("] ") else {
            continue;
        };
        if mac {
            if details.contains("AVFoundation video devices:") {
                video = true;
                continue;
            }
            if details.contains("AVFoundation audio devices:") {
                video = false;
                continue;
            }
            if !video {
                continue;
            }
            let Some((id, label)) = details.strip_prefix('[').and_then(|s| s.split_once("] "))
            else {
                continue;
            };
            // Newer AVFoundation listings append hardware identifiers such as
            // "  [uid:...]" to the display name. They are not part of the
            // name accepted by FFmpeg's video:audio input syntax.
            let label = label.split(" [uid:").next().unwrap_or_default();
            let label = label.split(" [serial:").next().unwrap_or_default().trim();
            if id.parse::<u32>().is_ok()
                && !label.is_empty()
                && !label.to_ascii_lowercase().contains("screen")
                && !label.contains(':')
            {
                // Prefer the name on macOS. Device indices can change when
                // another camera is unplugged, even becoming a screen index.
                cameras.push(json!({"id":label,"name":label}));
            }
        } else if let Some(name) = details
            .trim()
            .strip_suffix(" (video)")
            .and_then(|s| s.strip_prefix('"'))
            .and_then(|s| s.strip_suffix('"'))
            && !name.is_empty()
            && !name.contains(':')
            && !name.to_ascii_lowercase().contains("screen")
        {
            cameras.push(json!({"id":name,"name":name}));
        }
    }
    cameras
}

// Device enumeration runs on the desktop command worker. Bound it so a
// driver which stalls or floods stderr cannot hold up Stop or window close.
#[cfg(any(all(test, unix), target_os = "macos", target_os = "windows"))]
async fn scan_devices(mut cmd: Command, timeout: Duration) -> Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    const LIMIT: u64 = 256 * 1024;
    let mut child = cmd
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("Cannot start FFmpeg. Install FFmpeg on PATH and restart the app.")?;
    let mut output = child
        .stderr
        .take()
        .context("missing device list")?
        .take(LIMIT + 1);
    let mut bytes = Vec::new();
    let result = tokio::time::timeout(timeout, async {
        output.read_to_end(&mut bytes).await?;
        ensure!(bytes.len() as u64 <= LIMIT, "FFmpeg device list too long");
        // FFmpeg normally exits with an error after listing devices.
        child.wait().await?;
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("Camera discovery timed out. Check permissions and refresh cameras.")
    .and_then(|v| v);
    if result.is_err() {
        let _ = child.kill().await;
    }
    result?;
    Ok(bytes)
}

pub fn devices() -> Result<Value> {
    #[cfg(target_os = "linux")]
    {
        let mut paths = std::fs::read_dir("/dev")?
            .flatten()
            .filter(|d| d.file_name().to_string_lossy().starts_with("video"))
            .map(|e| e.path())
            .collect::<Vec<_>>();
        paths.sort();
        let inputs = paths
            .iter()
            .filter_map(|path| {
                let file = path.file_name()?.to_str()?;
                file.strip_prefix("video")?.parse::<u32>().ok()?;
                let name = std::fs::read_to_string(format!("/sys/class/video4linux/{file}/name"))
                    .unwrap_or_default();
                Some(json!({"id":path,"name":name.trim()}))
            })
            .collect::<Vec<_>>();
        Ok(json!({"cameras":paths,"video_inputs":inputs,"audio":"ALSA device names, e.g. default"}))
    }
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        let format = if cfg!(target_os = "macos") {
            "avfoundation"
        } else {
            "dshow"
        };
        let mut cmd = Command::new("ffmpeg");
        #[cfg(windows)]
        cmd.creation_flags(0x08000000);
        cmd.args([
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
        ]);
        let bytes = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(scan_devices(cmd, Duration::from_secs(8)))?;
        let list = String::from_utf8_lossy(&bytes);
        Ok(json!({"devices":list,"video_inputs":video_inputs(&list,cfg!(target_os="macos"))}))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    bail!("capture unavailable")
}

// Share the selected input and capture settings with the video-only probe.
fn camera_input(cmd: &mut Command, cam: &str, mic: Option<&str>) -> Result<()> {
    words(cam, 200)?;
    ensure!(!cam.trim().is_empty(), "camera required");
    if let Some(m) = mic {
        words(m, 200)?;
        ensure!(!m.trim().is_empty(), "empty microphone ID");
    }
    if cfg!(any(target_os = "macos", target_os = "windows")) {
        ensure!(
            !cam.contains(':') && !mic.is_some_and(|m| m.contains(':')),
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
            &format!("{}:{}", cam, mic.unwrap_or("none")),
        ]);
    } else if cfg!(target_os = "windows") {
        let src = match mic {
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
        if let Some(m) = mic {
            cmd.args(["-f", "alsa", "-i", m]);
        }
    }
    Ok(())
}

impl Start {
    pub fn resolve_format(&mut self, check_node: impl FnOnce() -> Result<()>) -> Result<()> {
        if self.projection != AUTO {
            return Ok(());
        }
        let Some(camera) = self.camera.as_deref() else {
            self.projection = 360;
            return Ok(());
        };
        if self.layout == "sbs-lr" {
            self.projection = 180;
            return Ok(());
        }

        // Validate consent, input syntax, encoder and metadata before any
        // device access. Never probe just because someone listed cameras.
        self.projection = 0;
        prepare(self)?;
        check_node()?;
        let (projection, layout) = detect::camera(camera)?;
        self.projection = projection;
        self.layout = layout.into();
        if projection == 180 && layout == "mono" {
            self.width = self.width.min(1920);
        }
        Ok(())
    }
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
    let w = a.width;
    let h = match (a.projection, a.layout.as_str()) {
        (0, _) => w * 9 / 16,
        (180, "mono") => w,
        _ => w / 2,
    };
    ensure!(h <= 2160, "mono 180 needs --width 1920 or smaller");
    let filter = if a.projection == 0 {
        // Preserve display aspect including non-square source pixels. Use even
        // dimensions for YUV420 and pad conventional cameras to a 16:9 frame.
        format!(
            "fps=30,scale=w='max(2,2*trunc(min({w},{h}*dar)/2))':h='max(2,2*trunc(min({h},{w}/dar)/2))',setsar=1,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:black"
        )
    } else {
        format!("fps=30,scale={w}:{h},setsar=1")
    };
    let mut cmd = Command::new("ffmpeg");
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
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
        camera_input(&mut cmd, cam, a.mic.as_deref())?;
    }
    let encoder = match a.encoder.as_str() {
        "auto" if cfg!(target_os = "macos") && !a.test_pattern => "h264_videotoolbox",
        "auto" | "software" => "libx264",
        "videotoolbox" => "h264_videotoolbox",
        "nvenc" => "h264_nvenc",
        "qsv" => "h264_qsv",
        _ => bail!("unknown encoder"),
    };
    cmd.args(["-map", "0:v:0"]);
    if a.camera.is_some() && a.mic.is_none() {
        cmd.arg("-an");
    } else {
        let audio = if a.test_pattern || (cfg!(target_os = "linux") && a.mic.is_some()) {
            "1:a:0"
        } else {
            "0:a:0?"
        };
        cmd.args(["-map", audio]);
    }
    cmd.args(["-vf", &filter, "-c:v", encoder, "-pix_fmt", "yuv420p"]);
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

    pub(crate) async fn stop_capture(&self, expected: Option<&str>) -> Result<bool> {
        let mut done = {
            let mut s = self.lock();
            let Some(running) = s.capture.as_mut() else {
                return Ok(false);
            };
            if expected.is_some_and(|id| id != running.id) {
                return Ok(false);
            }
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
            .context("FFmpeg could not start. Install FFmpeg on PATH and restart PeerTubeVR.")?;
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
                        status = child.wait() => bail!("FFmpeg stopped ({}). Check camera permission, close other camera apps and verify the input and encoder.", status?),
                        _ = timer.tick() => {}
                    }
                    ensure!(Instant::now() < deadline, "capture stalled");
                    let file = dir.path().join(format!("seg{next}.m4s"));
                    if !file.is_file() { continue }
                    ensure!(file.metadata()?.len() <= MAX as u64, "fragment too large");
                    let bytes=std::fs::read(file)?;
                    if (next-1).is_multiple_of(30)
                        && let Ok(init)=std::fs::read(dir.path().join("init.mp4")) {
                        node.make_preview(stream.clone(),init,bytes.clone());
                    }
                    let packet = Stored::new(&stream,next,bytes)?;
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
            s.previews.remove(&stream);
            s.capture = None;
            s.capture_error = result.err().map(|e| e.to_string());
            let _ = finished.send(true);
        });
        Ok(json!({"id":id,"state":"starting","visibility":"public"}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn device_list_is_bounded_without_opening_hardware() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo camera >&2 && exit 1"]);
        assert_eq!(
            scan_devices(cmd, Duration::from_secs(2)).await.unwrap(),
            b"camera\n"
        );
        let mut cmd = Command::new("sleep");
        cmd.arg("5");
        let err = scan_devices(cmd, Duration::from_millis(25))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out"));
    }
    use clap::Parser;

    #[derive(Parser)]
    struct CaptureArgs {
        #[command(flatten)]
        start: Start,
    }

    #[test]
    fn mac_camera_names_exclude_avfoundation_identifiers() {
        let mac = "[AVFoundation indev @ 0x1] AVFoundation video devices:\n\
                   [AVFoundation indev @ 0x1] [0] FaceTime HD Camera  [uid:example-id]\n\
                   [AVFoundation indev @ 0x1] [1] USB Camera [uid:123] [serial:456]\n\
                   [AVFoundation indev @ 0x1] [2] Capture screen 0\n\
                   [AVFoundation indev @ 0x1] AVFoundation audio devices:\n\
                   [AVFoundation indev @ 0x1] [0] Mic  [uid:audio]";
        assert_eq!(
            video_inputs(mac, true),
            vec![
                json!({"id":"FaceTime HD Camera","name":"FaceTime HD Camera"}),
                json!({"id":"USB Camera","name":"USB Camera"}),
            ]
        );
    }

    #[test]
    fn only_video_devices_are_offered_as_webcams() {
        let mac = "[AVFoundation indev @ 0x1] AVFoundation video devices:\n\
                   [AVFoundation indev @ 0x1] [0] FaceTime HD Camera\n\
                   [AVFoundation indev @ 0x1] [1] Capture screen 0\n\
                   [AVFoundation indev @ 0x1] AVFoundation audio devices:\n\
                   [AVFoundation indev @ 0x1] [0] Built-in Microphone";
        assert_eq!(
            video_inputs(mac, true),
            vec![json!({"id":"FaceTime HD Camera","name":"FaceTime HD Camera"})]
        );
        let windows = r#"[dshow @ 0001] "Integrated Webcam" (video)
[dshow @ 0001] "Screen Capturer" (video)
[dshow @ 0001] Alternative name "@device_pnp_"
[dshow @ 0001] "Internal Microphone" (audio)"#;
        assert_eq!(
            video_inputs(windows, false),
            vec![json!({"id":"Integrated Webcam","name":"Integrated Webcam"})]
        );
    }

    #[test]
    fn auto_camera_checks_consent_before_access_and_does_not_change_other_sources() {
        let mut source = CaptureArgs::parse_from([
            "capture",
            "--camera",
            "Integrated Camera",
            "--title",
            "Desk",
        ])
        .start;
        assert_eq!(source.projection, AUTO);
        assert!(
            source
                .resolve_format(|| panic!("no camera access before consent"))
                .is_err()
        );
        let mut demo =
            CaptureArgs::parse_from(["capture", "--test-pattern", "--title", "Example"]).start;
        demo.resolve_format(|| panic!("test pattern must never probe a device"))
            .unwrap();
        assert_eq!(demo.projection, 360);
        assert!(projection("auto").is_err());
    }

    #[test]
    fn explicit_camera_projection_preserves_consent_and_silent_audio() {
        let camera = if cfg!(any(target_os = "macos", windows)) {
            "Integrated Webcam"
        } else {
            "/dev/video0"
        };
        let mut a = CaptureArgs::parse_from([
            "capture",
            "--camera",
            camera,
            "--title",
            "Desk",
            "--projection",
            "flat",
            "--width",
            "1280",
            "--mbps",
            "3",
        ])
        .start;
        assert!(prepare(&a).is_err());
        a.confirm_live = true;
        let (info, cmd) = prepare(&a).unwrap();
        assert_eq!(info.projection, 0);
        let args = cmd
            .as_std()
            .get_args()
            .map(|s| s.to_str().unwrap())
            .collect::<Vec<_>>();
        assert!(args.contains(&"-an"));
        assert!(args.iter().any(|s| s.contains("pad=1280:720:")));
        let input = if cfg!(target_os = "macos") {
            "Integrated Webcam:none"
        } else if cfg!(windows) {
            "video=Integrated Webcam"
        } else {
            "/dev/video0"
        };
        assert!(args.contains(&input));
        a.layout = "sbs-lr".into();
        assert!(prepare(&a).is_err());
        assert!(projection("90").is_err());
    }
}
