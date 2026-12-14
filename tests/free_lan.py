"""Exercise free relay + direct routes and a single starter balance across publishers."""
from base64 import b64decode
import json
import time
import subprocess
from swarm import command, disposable, launch, metered, run, get, wait, shutdown, expect_gone

START = 1_000_000_000

def broadcast(home):
    return run(home, "stream", "start", "--test-pattern", "--title", "Studio",
               "--width", "960", "--mbps", "1", "--confirm-live")["id"]

def find(viewer, stream):
    return next((r for r in run(viewer, "search", "--thumbnails", "--", "Studio")["streams"]
                 if r["id"] == stream and r["segments"] >= 2), {})

def play(viewer, stream, budget):
    url = run(viewer, "watch", stream, "--max-spend", budget, "--yes")["playlist"]
    base = url.rsplit("/", 1)[0] + "/"
    part = [p for p in get(url).decode().splitlines() if p.endswith(".m4s")][-1]
    assert get(base + "init.mp4")
    data = get(base + part)
    assert len(data) > 1 and get(base + part) == data
    return len(data)

def check(root):
    pub, relay, viewer = [root/name for name in ("pub", "relay", "viewer")]
    tiny = ["--monthly-limit", "1B"]
    a = launch(pub, *tiny, "--test-credit", "0B")
    b = launch(relay, *tiny, "--relay", "--peer", a)
    launch(viewer, *tiny, "--peer", b)
    assert run(viewer, "status")["credit_bytes"] == START
    stream = broadcast(pub)
    wait(lambda: find(viewer, stream).get("thumbnail"))
    row = find(viewer, stream)
    assert row["lan"] and row["routes"] == 1 and row["preferred_peer"] == b.split("/")[-1]
    assert abs(time.time() - row["captured"]) < 300
    jpeg = b64decode(row["thumbnail"], validate=True)
    assert jpeg.startswith(b"\xff\xd8") and jpeg.endswith(b"\xff\xd9") and len(jpeg) <= 65536
    known = json.dumps({stream:row["captured"]})
    hit = run(viewer,"search","--thumbnails","--known-previews",known)["streams"][0]
    assert hit["captured"] == row["captured"] and "thumbnail" not in hit
    assert run(viewer, "status")["viewing"] is None
    n = play(viewer, stream, "1B")
    v = run(viewer, "status")
    r = run(relay, "status")
    p = run(pub, "status")
    assert v["remaining"] == 1 and v["viewing_lan"] and v["lan_downloaded"] >= n
    assert r["lan_uploaded"] >= n and r["lan_downloaded"] >= n and r["relayed"] >= n
    assert v["credit_bytes"] == r["credit_bytes"] == START and p["credit_bytes"] == 0
    assert not any(s["downloaded"] or s["uploaded"] for s in (v, r, p))
    print("PASS signed JPEG via relay, free relay playback under one-byte caps, no earnings or debits")
    # Advertise the same stream via a relay whose upstream is metered.
    # A session that opened for free must never fall back to spending.
    alternative = root/"alternative"
    c = metered(alternative, "--relay", "--peer", a)
    run(viewer, "peers", "add", c)
    wait(lambda: find(viewer, stream).get("routes") == 2)
    assert find(viewer, stream)["preferred_peer"] == b.split("/")[-1]
    url = run(viewer, "watch", stream, "--max-spend", "5MB", "--yes")["playlist"]
    assert run(viewer, "status")["viewing_lan"]
    run(relay, "relay", "pause")
    wait(lambda: find(viewer, stream).get("lan") is False)
    part = [p for p in get(url).decode().splitlines() if p.endswith(".m4s")][-1]
    expect_gone(url.rsplit("/", 1)[0] + "/" + part, "lan-lost")
    assert run(viewer, "status")["remaining"] == 5_000_000
    assert run(alternative, "status")["relayed"] == 0
    # A click on a stale free listing must not silently authorize payment.
    previous = run(viewer, "status")["playback_id"]
    result = subprocess.run(command(viewer, "watch", stream, "--max-spend", "0B", "--yes"),
                            capture_output=True, timeout=10)
    assert result.returncode and b"Free LAN route unavailable" in result.stderr
    assert run(viewer, "status")["playback_id"] == previous
    run(viewer, "close")
    shutdown(alternative)
    run(relay, "relay", "resume")
    wait(lambda: find(viewer, stream).get("lan"))
    print("PASS free route preferred with two choices, no automatic switch to metered video")
    run(viewer, "peers", "add", a)
    wait(lambda: find(viewer, stream).get("routes") == 2)
    run(relay, "relay", "pause")
    wait(lambda: find(viewer, stream).get("routes") == 1 and find(viewer, stream).get("preferred_peer") == a.split("/")[-1])
    run(viewer, "close")
    play(viewer, stream, "0B")
    assert run(viewer, "status")["remaining"] == 0
    assert run(viewer, "status")["credit_bytes"] == START
    print("PASS automatic direct route after pausing relay")
    for home in [viewer, relay, pub]:
        shutdown(home)

    credit = START
    for publisher in [root/"internet1", root/"internet2"]:
        address = metered(publisher)
        metered(viewer, "--peer", address)
        assert run(viewer, "status")["credit_bytes"] == credit
        stream = broadcast(publisher)
        wait(lambda: find(viewer, stream))
        assert not find(viewer, stream)["lan"]
        credit -= play(viewer, stream, "5MB")
        assert run(viewer, "status")["credit_bytes"] == credit
        shutdown(viewer)
        shutdown(publisher)
    print("PASS internet debits once per fragment across publishers and viewer restart")

    # Only the publisher treats loopback as internet. Its Directory response
    # cannot grant the relay a free upstream, even though the last hop is LAN.
    remote = root/"remote"
    a = metered(remote)
    b = launch(relay, "--relay", "--peer", a)
    launch(viewer, "--peer", b)
    stream = broadcast(remote)
    wait(lambda: find(viewer, stream))
    assert not find(viewer, stream)["lan"]
    paid = play(viewer, stream, "5MB")
    assert run(viewer, "status")["credit_bytes"] == credit - paid
    assert run(remote, "status")["credit_bytes"] == START + paid
    assert run(relay, "wallet", "balance", "--publisher", a.split("/")[-1])["test_bytes"] == START
    print("PASS internet source behind a local relay charges once and gives no credit for the LAN delivery")

if __name__ == "__main__":
    disposable(check)
