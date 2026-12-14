"""Two Linux nodes, isolated Docker LAN, real discovery and bidirectional media.
Camera stand-in replays host-generated HLS. No devices or external network.
Usage: python3 tests/lan.py /absolute/path/to/linux-x64/ptvr
Requires local debian:bookworm-slim (amd64), Docker and host FFmpeg.
"""
import json
from pathlib import Path
import subprocess as sp
import sys
import tempfile
import time
from urllib.parse import urlsplit
import uuid


def docker(*args, **kw):
    return sp.check_output(["docker", *args], timeout=30, **kw)


def cli(node, *args):
    return json.loads(docker("exec", node, "/ptvr", "--json", *args))


def wait(predicate):
    end = time.monotonic() + 30
    while time.monotonic() < end:
        if predicate():
            return
        time.sleep(0.5)
    raise TimeoutError(predicate)


def fixture(directory):
    sp.run(["ffmpeg", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc2=size=960x540:rate=30",
            "-an", "-t", "8", "-c:v", "libx264", "-preset", "ultrafast", "-g", "60",
            "-b:v", "1M", "-f", "hls", "-hls_time", "2", "-hls_segment_type", "fmp4",
            "-start_number", "1", "-hls_segment_filename", "seg%d.m4s", "live.m3u8"],
           cwd=directory, check=True, timeout=30)
    script = directory / "ffmpeg"
    script.write_text("""#!/bin/sh
set -eu
case " $* " in
  *" -f v4l2 -i /dev/video0 "*" -an "*"pad=960:540:"*) ;;
  *) exit 1 ;;
esac
cp /fixture/init.mp4 .
for n in 1 2 3 4; do
    cp "/fixture/seg$n.m4s" next
    mv next "seg$n.m4s"
    sleep 1
done
exec sleep 60
""")
    directory.chmod(0o755)
    script.chmod(0o755)


def get(node, url):
    address = urlsplit(url)
    assert address.hostname == "127.0.0.1"
    # Debian slim includes bash but neither curl nor Python.
    request = r"""
exec 3<>/dev/tcp/127.0.0.1/"$1"
printf 'GET %s HTTP/1.0\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n' "$2" >&3
cat <&3
"""
    raw = docker("exec", node, "bash", "-ec", request, "get", str(address.port), address.path)
    status, data = raw.split(b"\r\n\r\n", 1)
    assert b" 200 " in status, status
    return data


def exercise(nodes, directory):
    def ready(node):
        return sp.run(["docker", "exec", node, "test", "-s", "/tmp/ptvr/api.json"],
                      timeout=10).returncode == 0

    wait(lambda: all(ready(n) for n in nodes))
    a, b = nodes
    docker("exec", a, "bash", "-c", "exec 3>/dev/udp/224.0.0.251/5353")
    ids = {n: cli(n, "status")["wallet"] for n in nodes}
    wait(lambda: ids[b] in cli(a, "status")["peers"] and ids[a] in cli(b, "status")["peers"])
    print("PASS automatic LAN discovery between isolated hosts", flush=True)
    wait(lambda: cli(a, "status").get("speed_test_peer") == ids[b])
    sample = cli(a, "peers", "speed-test", "--lan-only")
    assert sample["peer"] == ids[b] and sample["lan"] and sample["bytes_each_way"] == 250_000
    assert min(sample[k] for k in ("upload_mbps", "download_mbps", "latency_ms")) > 0
    print("PASS speed test between idle LAN devices without any video", flush=True)
    streams = {}
    for n in nodes:
        streams[n] = cli(n, "stream", "start", "--camera", "/dev/video0",
                         "--title", n, "--width", "960", "--mbps", "1", "--confirm-live")["id"]

    def visible(n, other):
        assert cli(n, "status")["capture"]
        rows = cli(n, "search", "--projection", "flat")["streams"]
        return any(s["id"] == streams[other] and s["segments"] >= 4 for s in rows)

    wait(lambda: visible(a, b) and visible(b, a))
    urls = {}
    for n, other in [(a, b), (b, a)]:
        play = cli(n, "watch", streams[other], "--max-spend", "1B", "--yes")
        assert play["projection"] == 0 and play["layout"] == "mono"
        urls[n] = play["playlist"]
    for n in nodes:
        base = urls[n].rsplit("/", 1)[0]
        assert b"4.m4s" in get(n, urls[n])
        assert get(n, base + "/init.mp4") == (directory / "init.mp4").read_bytes()
        assert get(n, base + "/4.m4s") == (directory / "seg4.m4s").read_bytes()
        status = cli(n, "status")
        assert status["capture"] and status["viewing_lan"] and status["lan_peers"]
        assert status["credit_bytes"] == status["downloaded"] == status["uploaded"] == 0
        assert status["lan_downloaded"] > 1 and status["remaining"] == 1
    print("PASS zero balance and one-byte limits on LAN", flush=True)
    print("PASS simultaneous broadcast and playback, both directions, intact 2D video", flush=True)
    for n in nodes:
        cli(n, "close")
        assert cli(n, "stream", "stop")["stopped"]
    wait(lambda: all(not cli(n, "stream", "list")["streams"] for n in nodes))
    print("PASS both announcements withdrawn", flush=True)


def main(binary, directory):
    fixture(directory)
    network = "ptvr-test-" + uuid.uuid4().hex[:12]
    nodes = []
    # --internal removes the route to 224.0.0.251. Use a dedicated bridge
    # with a multicast route, no masquerading and no published ports.
    docker("network", "create", "--opt", "com.docker.network.bridge.enable_ip_masquerade=false", network)
    try:
        for suffix in ("-a", "-b"):
            name = network + suffix
            docker("run", "--platform", "linux/amd64", "--pull=never", "--name", name,
                   "--user", "65534:65534", "--cap-drop=ALL", "--security-opt=no-new-privileges",
                   "--read-only", "--network", network, "--tmpfs", "/tmp:rw,nosuid,nodev,noexec,size=64m",
                   "-v", f"{binary}:/ptvr:ro", "-v", f"{directory}:/fixture:ro",
                   "-e", "PATH=/fixture:/usr/bin:/bin", "-e", "PTVR_HOME=/tmp/ptvr",
                   "-d", "debian:bookworm-slim", "/ptvr", "node", "run", "--init",
                   "--test-credit", "0B", "--monthly-limit", "1B", "--lan", "--listen", "/ip4/0.0.0.0/udp/0/quic-v1")
            nodes.append(name)
        exercise(nodes, directory)
    except Exception:
        for node in nodes:
            sp.run(["docker", "logs", node], timeout=10)
        raise
    finally:
        for node in nodes:
            sp.run(["docker", "rm", "-f", node], timeout=15)
        docker("network", "rm", network)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as folder:
        main(Path(sys.argv[1]).resolve(strict=True), Path(folder).resolve())
