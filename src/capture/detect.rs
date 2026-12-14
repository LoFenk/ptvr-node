//! Resolve a selected camera to a supported, already stitched stream format.
//! Never infer a projection from an aspect ratio or a brand name alone.
use super::*;
use tokio::io::AsyncReadExt;

type Format = (u16, &'static str);
const FLAT: Format = (0, "mono");
const MONO_180: Format = (180, "mono");
const STEREO_180: Format = (180, "sbs-lr");
const MONO_360: Format = (360, "mono");

#[cfg(target_os = "linux")]
fn device_name(camera: &str) -> String {
    // camera_input has already limited the ID to /dev/videoN.
    let file = camera.trim_start_matches("/dev/");
    std::fs::read_to_string(format!("/sys/class/video4linux/{file}/name")).unwrap_or_default()
}

#[cfg(not(target_os = "linux"))]
fn device_name(camera: &str) -> String {
    camera.to_owned()
}

pub(super) fn camera(camera: &str) -> Result<Format> {
    let name = device_name(camera).trim().to_ascii_lowercase();
    // Avoid opening common integrated cameras twice, particularly on first
    // launch when the OS may still be asking for camera permission.
    if matches!(
        name.as_str(),
        "facetime hd camera"
            | "facetime hd camera (built-in)"
            | "facetime camera"
            | "facetime camera (built-in)"
            | "built-in isight"
            | "macbook camera"
            | "macbook air camera"
            | "macbook pro camera"
            | "integrated camera"
            | "integrated webcam"
            | "built-in webcam"
    ) {
        return Ok(FLAT);
    }
    let mut cmd = Command::new("ffprobe");
    cmd.kill_on_drop(true)
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null())
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries",
            "stream=width,height:stream_tags=projection,stereo_mode:stream_side_data=side_data_type,projection,type,inverted,bound_left,bound_right,bound_top,bound_bottom",
            "-of", "json"]);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    camera_input(&mut cmd, camera, None)?;
    let stream = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(probe(cmd))
        .unwrap_or_default();
    Ok(classify(&name, &stream))
}

// A probe failure must leave a usable camera available to FFmpeg. Never
// capture audio, save frames or leave the probe holding the device.
async fn probe(mut cmd: Command) -> Option<Value> {
    let mut child = cmd.spawn().ok()?;
    let mut stdout = child.stdout.take()?.take(16 * 1024 + 1);
    let mut bytes = Vec::new();
    let result = tokio::time::timeout(Duration::from_secs(3), async {
        stdout.read_to_end(&mut bytes).await?;
        child.wait().await
    })
    .await;
    match result {
        Ok(Ok(status)) if status.success() && bytes.len() <= 16 * 1024 => {
            let data: Value = serde_json::from_slice(&bytes).ok()?;
            data["streams"].as_array()?.first().cloned()
        }
        _ => {
            let _ = child.kill().await;
            None
        }
    }
}

fn classify(name: &str, stream: &Value) -> Format {
    let name = name.to_ascii_lowercase();
    let name = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let label = format!(" {name} ");
    let has = |term: &str| label.contains(&format!(" {term} "));
    if has("fisheye")
        || has("unstitched")
        || has("dualfisheye")
        || has("sbs rl")
        || has("right left")
        || has("top bottom")
    {
        return FLAT;
    }
    let mut projection = stream["tags"]["projection"].as_str().unwrap_or("");
    let mut stereo = match stream["tags"]["stereo_mode"].as_str() {
        Some("left_right" | "side_by_side") => true,
        None | Some("mono") => false,
        _ => return FLAT,
    };
    let mut half = false;
    for side in stream["side_data_list"].as_array().into_iter().flatten() {
        match side["side_data_type"].as_str() {
            Some("Spherical Mapping") => {
                projection = side["projection"].as_str().unwrap_or("");
                if projection == "tiled equirectangular" {
                    let left = side["bound_left"].as_u64().unwrap_or(0);
                    let right = side["bound_right"].as_u64().unwrap_or(0);
                    // FFprobe reports pixel bounds. Rounding a 0.32 fixed-point
                    // crop can put one extra pixel on the left and one less on the right.
                    let width = stream["width"].as_u64().unwrap_or(0);
                    if width == 0
                        || left.abs_diff(right) > 2
                        || left.saturating_add(right).abs_diff(width) > 2
                        || side["bound_top"].as_u64().unwrap_or(0) != 0
                        || side["bound_bottom"].as_u64().unwrap_or(0) != 0
                    {
                        return FLAT;
                    }
                    half = true;
                }
            }
            Some("Stereo 3D") => {
                if side["inverted"] == 1 || side["inverted"] == true {
                    return FLAT;
                }
                match side["type"].as_str() {
                    Some("side by side") => stereo = true,
                    Some("2D") => {}
                    _ => return FLAT,
                }
            }
            _ => {}
        }
    }
    let spherical = match projection {
        "half equirectangular" => {
            half = true;
            true
        }
        "equirectangular" | "tiled equirectangular" => true,
        "" => false,
        _ => return FLAT,
    };
    let vr180 = half
        || has("vr180")
        || has("vr 180")
        || has("180 vr")
        || has("180 stereo")
        || has("180 mono")
        || has("180 sbs")
        || has("180 equirectangular")
        || has("stereo 180")
        || has("3d 180")
        || has("180 3d");
    let vr360 = has("vr360")
        || has("vr 360")
        || has("360 vr")
        || has("360 mono")
        || has("360 panorama")
        || has("360 equirectangular")
        || has("panoramic 360");
    let pair = stereo || has("stereo") || has("sbs") || has("side by side") || has("3d");
    let panorama = has("equirectangular")
        || has("ricoh theta z1")
        || has("ricoh theta v")
        || has("ricoh theta x")
        || has("theta uvc blender")
        || has("insta360 x4")
        || has("insta360 x3")
        || has("insta360 x5")
        || has("360 camera")
        || has("360 webcam");
    let w = stream["width"].as_u64().unwrap_or(0);
    let h = stream["height"].as_u64().unwrap_or(0);
    let known_size = w > 0 && h > 0;
    let square = known_size && w == h;
    let wide = known_size && h.checked_mul(2) == Some(w);
    if vr180 && vr360 || pair && has("mono") {
        return FLAT;
    }
    if vr180 {
        if pair && !known_size || wide && !has("mono") {
            return STEREO_180;
        }
        if !pair && (!known_size || square) {
            return MONO_180;
        }
        return FLAT;
    }
    if spherical && !vr360 {
        if square && !pair {
            return MONO_180;
        }
        if wide && stereo {
            return STEREO_180;
        }
    }
    if !pair && (vr360 && !known_size || wide && (spherical || vr360 || panorama)) {
        return MONO_360;
    }
    FLAT
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_stitched_camera_modes_without_guessing_from_shape() {
        let wide = json!({"width":2880,"height":1440});
        let square = json!({"width":1440,"height":1440});
        let normal = json!({"width":1920,"height":1080});
        assert_eq!(classify("Insta360 Link", &normal), FLAT);
        assert_eq!(classify("Logitech C180", &square), FLAT);
        assert_eq!(classify("USB Camera", &wide), FLAT);
        assert_eq!(classify("Insta360 X4", &normal), FLAT);
        assert_eq!(classify("Insta360 X4", &wide), MONO_360);
        assert_eq!(classify("RICOH THETA Z1", &wide), MONO_360);
        assert_eq!(classify("VR180", &wide), STEREO_180);
        assert_eq!(classify("VR180", &square), MONO_180);
        assert_eq!(classify("VR180 mono", &wide), FLAT);
        assert_eq!(classify("VR180 Stereo", &normal), FLAT);
        assert_eq!(classify("VR180 Dual Fisheye", &wide), FLAT);
        assert_eq!(classify("VR180 SBS-RL", &wide), FLAT);
        assert_eq!(classify("VR360", &Value::Null), MONO_360);
        assert_eq!(classify("VR180 Stereo", &Value::Null), STEREO_180);
        assert_eq!(classify("Unknown", &Value::Null), FLAT);
    }

    #[test]
    fn spherical_and_stereo_metadata_must_describe_a_supported_layout() {
        let mut stream = json!({"width":1920,"height":960,"side_data_list":[
            {"side_data_type":"Spherical Mapping","projection":"equirectangular"}
        ]});
        assert_eq!(classify("Capture card", &stream), MONO_360);
        stream["width"] = json!(960);
        assert_eq!(classify("Capture card", &stream), MONO_180);
        stream["width"] = json!(1920);
        stream["side_data_list"][0] = json!({"side_data_type":"Spherical Mapping",
            "projection":"tiled equirectangular", "bound_left":960, "bound_right":960,
            "bound_top":0, "bound_bottom":0});
        stream["side_data_list"]
            .as_array_mut()
            .unwrap()
            .push(json!({
            "side_data_type":"Stereo 3D","type":"side by side","inverted":0}));
        assert_eq!(classify("Capture card", &stream), STEREO_180);
        stream["side_data_list"][0]["bound_left"] = json!(961);
        stream["side_data_list"][0]["bound_right"] = json!(959);
        assert_eq!(classify("Capture card", &stream), STEREO_180);
        stream["side_data_list"][0]["projection"] = json!("half equirectangular");
        assert_eq!(classify("Capture card", &stream), STEREO_180);
        stream["side_data_list"][0]["projection"] = json!("tiled equirectangular");
        stream["side_data_list"][1]["inverted"] = json!(1);
        assert_eq!(classify("Capture card", &stream), FLAT);
        stream["side_data_list"][1]["inverted"] = json!(0);
        stream["side_data_list"][0]["bound_left"] = json!(360);
        assert_eq!(classify("Capture card", &stream), FLAT);
        stream["side_data_list"][0]["projection"] = json!("cubemap");
        assert_eq!(classify("VR360", &stream), FLAT);
    }
}
