"""Short peer tests. No external speed service, real profile, camera or media."""
import subprocess as sp
from swarm import command, disposable, launch, metered, run, shutdown, wait


def refused(home, expected, *args):
    result = sp.run(command(home, "peers", "speed-test", *args), capture_output=True, timeout=10)
    assert result.returncode and expected in result.stderr, result


def connected(home):
    return wait(lambda: run(home, "status").get("speed_test_peer"))


def check_sample(sample, peer, lan):
    assert sample["peer"] == peer and sample["lan"] is lan
    assert sample["bytes_each_way"] == 250_000
    assert all(sample[key] > 0 for key in ("latency_ms", "upload_mbps", "download_mbps"))


def totals(home, amount):
    status = run(home, "status")
    assert status["uploaded"] == status["downloaded"] == amount
    assert status["credit_bytes"] == status["sent_total"] == status["received_total"] == 0
    assert status["relayed"] == 0 and not status["viewing"] and not status["capture"]


def free(root):
    a, b = root / "a", root / "b"
    opts = ["--monthly-limit", "1B", "--test-credit", "0B"]
    addr = launch(a, *opts)
    refused(a, b"no compatible device")
    launch(b, *opts)
    # Mirror both desktop forms, including the option terminator.
    assert run(b, "wallet", "nickname", "--", "Studio")["nickname"] == "Studio"
    assert run(b, "peers", "add", "--", addr)["dialing"] == addr
    peer = connected(b)
    check_sample(run(b, "peers", "speed-test", "--peer", peer, "--lan-only"), peer, True)
    refused(b, b"speed test busy")
    totals(a, 0)
    totals(b, 0)
    shutdown(a)
    wait(lambda: not run(b, "status")["peers"])
    refused(b, b"device unavailable", "--peer", peer)
    print("PASS offline, zero-credit LAN, cooldown, disconnect and unchanged counters")


def internet(root):
    a, b, c = root / "a", root / "b", root / "c"
    addr = metered(a, "--test-credit", "0B")
    metered(b, "--peer", addr, "--test-credit", "0B")
    peer = connected(b)
    refused(b, b"local device disconnected", "--peer", peer, "--lan-only")
    check_sample(run(b, "peers", "speed-test"), peer, False)
    totals(a, 250_000)
    totals(b, 250_000)
    metered(c, "--peer", addr, "--monthly-limit", "499999B", "--test-credit", "0B")
    connected(c)
    refused(c, b"speed test data limit")
    totals(c, 0)
    d = root / "d"
    metered(d, "--peer", run(c, "status")["addresses"][0], "--test-credit", "0B")
    connected(d)
    refused(d, b"speed test data limit")
    totals(d, 0)
    print("PASS metered test, LAN-only safeguard, monthly cap and no change to credit")


if __name__ == "__main__":
    disposable(free)
    disposable(internet)
