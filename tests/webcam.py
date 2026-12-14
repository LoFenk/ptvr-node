"""Test local webcam publishing with no real camera, microphone or LAN.

Exercise the real encoder with synthetic flat and panoramic cameras on macOS or Linux.
Only the device listing and input arguments are replaced. The two Rust
profiles, transport, billing, HLS and decode path are real.
"""
import json
import os
from pathlib import Path
import shutil
import struct
import subprocess as sp
import sys
from swarm import disposable, get, launch, run, wait


def tagged_source(ffmpeg, path, size, half, stereo):
    """Tag a one-frame MP4 with Spherical Video V2 and optional stereo boxes.

    Keep moov after mdat so adding boxes leaves all chunk offsets intact.
    The selected input is simulated, but FFprobe interprets the real metadata.
    """
    sp.run([ffmpeg, "-v", "error", "-f", "lavfi", "-i", f"color=size={size}",
            "-frames:v", "1", "-an", "-c:v", "libx264", str(path)], check=True, timeout=10)

    def box(kind, payload):
        return struct.pack(">I", len(payload) + 8) + kind + payload

    def full(kind, payload):
        return box(kind, bytes(4) + payload)

    margin = 1 << 30 if half else 0
    bounds = struct.pack(">IIII", 0, 0, margin, margin)
    projection = box(b"proj", full(b"prhd", bytes(12)) + full(b"equi", bounds))
    metadata = box(b"sv3d", full(b"svhd", b"ptvr\0") + projection)
    if stereo:
        metadata += full(b"st3d", bytes([2]))  # left then right

    data = bytearray(path.read_bytes())
    assert data.index(b"mdat") < data.index(b"moov")
    pos = 0
    for kind in (b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stsd", b"avc1"):
        pos = data.index(kind, pos + 4) - 4
        length = struct.unpack_from(">I", data, pos)[0]
        struct.pack_into(">I", data, pos, length + len(metadata))
    data[pos+length:pos+length] = metadata
    path.write_bytes(data)


def check(root):
    ffmpeg = shutil.which("ffmpeg")
    ffprobe = shutil.which("ffprobe")
    assert ffmpeg and ffprobe and sys.platform in ("darwin", "linux")
    # Place a private shim ahead of FFmpeg only for this test process.
    shim = root / "ffmpeg"
    shim.write_text(r'''#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
args = sys.argv[1:]
if "-list_devices" in args:
    print("[AVFoundation indev @ 1] AVFoundation video devices:", file=sys.stderr)
    print("[AVFoundation indev @ 1] [0] Test Webcam  [uid:mock-camera]", file=sys.stderr)
    print("[AVFoundation indev @ 1] [1] Capture screen 0", file=sys.stderr)
    print("[AVFoundation indev @ 1] AVFoundation audio devices:", file=sys.stderr)
    print("[AVFoundation indev @ 1] [0] Test Mic", file=sys.stderr)
    sys.exit(1)
start, end = args.index("-f"), args.index("-i") + 2
expected = (["-f", "avfoundation", "-framerate", "30", "-i", "Test Webcam:none"]
            if sys.platform == "darwin" else ["-f", "v4l2", "-i", "/dev/video998876"])
assert args[start:end] == expected, args
root = Path(__file__).parent
config = json.loads((root / "fixture.json").read_text())
size = config["size"]
if Path(__file__).name == "ffprobe":
    assert "-select_streams" in args and "v:0" in args
    (root / "probed").touch()
    args[start:end] = ["-f", "lavfi", "-i", f"color=size={size}:rate=30"]
    if config.get("fail"):
        sys.exit(1)
    if "input" in config:
        args[start:start+4] = ["-i", config["input"]]
    os.execv(os.environ["TEST_FFPROBE"], ["ffprobe", *args])
assert "-an" in args, args
args[start:end] = ["-re", "-f", "lavfi", "-i", f"color=white:size={size}:rate=30"]
exe = os.environ["TEST_FFMPEG"]
os.execv(exe, [exe, *args])
''')
    shim.chmod(0o700)
    shutil.copy2(shim, root / "ffprobe")
    fixture = root / "fixture.json"
    fixture.write_text(json.dumps({"size":"640x480"}))
    os.environ["TEST_FFPROBE"] = ffprobe
    os.environ["TEST_FFMPEG"] = ffmpeg
    os.environ["PATH"] = str(root) + os.pathsep + os.environ["PATH"]
    publisher, viewer = root / "camera", root / "viewer"
    addr = launch(publisher, "--test-credit", "1GB")
    launch(viewer, "--peer", addr)
    camera = "/dev/video998876"
    if sys.platform == "darwin":
        devices = run(publisher, "devices")["video_inputs"]
        assert devices == [{"id": "Test Webcam", "name": "Test Webcam"}], devices
        camera = devices[0]["id"]
    assert not (root / "probed").exists()
    stream = run(publisher, "stream", "start", "--camera", camera, "--title", "Laptop",
                 "--width", "1280", "--mbps", "3", "--confirm-live")["id"]
    assert (root / "probed").exists()

    def ready():
        status = run(publisher, "status")
        assert not status["capture_error"], status
        rows = run(viewer, "search", "--projection", "flat")["streams"]
        return any(s["id"] == stream and s["segments"] >= 3 for s in rows)

    wait(ready)
    url = run(viewer, "watch", stream, "--max-spend", "10MB", "--yes")["playlist"]
    part = next(s for s in get(url).decode().splitlines() if s.endswith(".m4s"))
    base = url.rsplit("/", 1)[0] + "/"
    data = get(base + "init.mp4") + get(base + part)
    probe = sp.check_output([ffprobe, "-loglevel", "error", "-show_entries",
                             "stream=codec_type,width,height", "-of", "json", "pipe:0"],
                            input=data, timeout=10)
    assert json.loads(probe)["streams"] == [{"codec_type": "video", "width": 1280, "height": 720}]
    frame = sp.check_output([ffmpeg, "-loglevel", "error", "-i", "pipe:0", "-frames:v", "1",
                             "-pix_fmt", "gray", "-f", "rawvideo", "pipe:1"], input=data, timeout=10)
    # 4:3 inside 1280x720 should have a 960-pixel image and two 160-pixel bars.
    line = frame[360*1280:361*1280]
    assert max(line[:156] + line[-156:]) < 25 and min(line[164:-164]) > 225
    run(viewer, "close")
    assert run(publisher, "stream", "stop")["stopped"]
    print("PASS silent webcam, 4:3 source preserved at 1280x720, received and decoded")


    for projection, layout, width, height, size in [
        (360, "mono", 960, 480, "960x480"),
        (180, "mono", 1920, 1920, "640x640"),
        (180, "sbs-lr", 960, 480, "960x480"),
        (0, "mono", 960, 540, "960x480"),
    ]:
        config = {"size": size, "fail": projection == 0}
        if projection:
            path = root / f"{projection}-{layout}.mp4"
            tagged_source(ffmpeg, path, size, projection == 180, layout == "sbs-lr")
            config["input"] = str(path)
        fixture.write_text(json.dumps(config))
        source = run(publisher, "stream", "start", "--camera", camera, "--title", "Synthetic",
                     "--projection=auto", "--width", "3840" if height == 1920 else "960",
                     "--mbps", "3", "--confirm-live")
        def published():
            status = run(publisher, "status")
            assert not status["capture_error"], status
            if status["broadcast"] != source["id"]:
                return False
            assert (status["broadcast_projection"], status["broadcast_layout"]) == (projection, layout)
            rows = run(viewer, "search")["streams"]
            return next((s for s in rows if s["id"] == source["id"]), None)
        listing = wait(published)
        assert (listing["projection"], listing["layout"]) == (projection, layout)
        info = run(viewer, "watch", source["id"], "--max-spend", "10MB", "--yes")
        assert (info["projection"], info["layout"]) == (projection, layout)
        url = info["playlist"]
        part = next(s for s in get(url).decode().splitlines() if s.endswith(".m4s"))
        base = url.rsplit("/", 1)[0] + "/"
        data = get(base + "init.mp4") + get(base + part)
        probe = sp.check_output([ffprobe, "-v", "error", "-show_entries",
                                 "stream=width,height", "-of", "json", "pipe:0"],
                                input=data, timeout=10)
        assert json.loads(probe)["streams"] == [{"width":width,"height":height}]
        run(viewer, "close")
        assert run(publisher, "stream", "stop")["stopped"]
        print(f"PASS auto {projection} {layout} at {width}x{height}", flush=True)


if __name__ == "__main__":
    disposable(check)
