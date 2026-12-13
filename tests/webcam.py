"""Test local webcam publishing with no real camera, microphone or LAN.

Use the real FFmpeg encoder and a synthetic 4:3 input on macOS or Linux.
Only the device listing and input arguments are replaced. The two Rust
profiles, transport, billing, HLS and decode path are real.
"""
import json
import os
from pathlib import Path
import shutil
import subprocess as sp
import sys
from swarm import disposable, get, launch, run, wait


def check(root):
    ffmpeg = shutil.which("ffmpeg")
    assert ffmpeg and sys.platform in ("darwin", "linux")
    # Place a private shim ahead of FFmpeg only for this test process.
    shim = root / "ffmpeg"
    shim.write_text(r'''#!/usr/bin/env python3
import os, sys
args = sys.argv[1:]
if "-list_devices" in args:
    print("[AVFoundation indev @ 1] AVFoundation video devices:", file=sys.stderr)
    print("[AVFoundation indev @ 1] [0] Test Webcam", file=sys.stderr)
    print("[AVFoundation indev @ 1] [1] Capture screen 0", file=sys.stderr)
    print("[AVFoundation indev @ 1] AVFoundation audio devices:", file=sys.stderr)
    print("[AVFoundation indev @ 1] [0] Test Mic", file=sys.stderr)
    sys.exit(1)
start, end = args.index("-f"), args.index("-i") + 2
expected = (["-f", "avfoundation", "-framerate", "30", "-i", "Test Webcam:none"]
            if sys.platform == "darwin" else ["-f", "v4l2", "-i", "/dev/video0"])
assert args[start:end] == expected and "-an" in args, args
args[start:end] = ["-re", "-f", "lavfi", "-i", "color=white:size=640x480:rate=30"]
exe = os.environ["TEST_FFMPEG"]
os.execv(exe, [exe, *args])
''')
    shim.chmod(0o700)
    os.environ["TEST_FFMPEG"] = ffmpeg
    os.environ["PATH"] = str(root) + os.pathsep + os.environ["PATH"]
    publisher, viewer = root / "camera", root / "viewer"
    addr = launch(publisher, "--test-credit", "1GB")
    launch(viewer, "--peer", addr)
    camera = "/dev/video0"
    if sys.platform == "darwin":
        devices = run(publisher, "devices")["video_inputs"]
        assert devices == [{"id": "Test Webcam", "name": "Test Webcam"}], devices
        camera = devices[0]["id"]
    stream = run(publisher, "stream", "start", "--camera", camera, "--title", "Laptop",
                 "--projection", "flat", "--width", "1280", "--mbps", "3", "--confirm-live")["id"]

    def ready():
        status = run(publisher, "status")
        assert not status["capture_error"], status
        rows = run(viewer, "search", "--projection", "flat")["streams"]
        return any(s["id"] == stream and s["segments"] >= 3 for s in rows)

    wait(ready)
    url = run(viewer, "watch", stream, "--player", "url", "--max-spend", "10MB", "--yes")["playlist"]
    part = next(s for s in get(url).decode().splitlines() if s.endswith(".m4s"))
    base = url.rsplit("/", 1)[0] + "/"
    data = get(base + "init.mp4") + get(base + part)
    probe = sp.check_output(["ffprobe", "-loglevel", "error", "-show_entries",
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


if __name__ == "__main__":
    disposable(check)
