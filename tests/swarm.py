"""Local, disposable relay test. Does not touch any real user profile or camera."""
import json
import os
from pathlib import Path
import subprocess as sp
from tempfile import TemporaryDirectory
import time
import urllib.request as http
from urllib.error import HTTPError

BIN = Path(__file__).resolve().parents[1] / "target/release" / ("ptvr.exe" if os.name == "nt" else "ptvr")
nodes = []

def command(home, *args):
    return [str(BIN), "--home", str(home), "--json", *args]

def run(home, *args):
    p = sp.run(command(home, *args), stdout=sp.PIPE, timeout=16, check=True)
    return json.loads(p.stdout)

def wait(predicate, seconds=25):
    until = time.monotonic() + seconds
    while time.monotonic() < until:
        v = predicate()
        if v:
            return v
        time.sleep(.25)
    raise TimeoutError("timed out waiting for " + str(predicate))

def launch(home, *args):
    p = sp.Popen(command(home, "node","run","--init",*args))
    nodes.append((home,p))
    def ready():
        if p.poll() is not None:
            raise RuntimeError("node failed to start")
        if (home/"api.json").is_file():
            return run(home,"status")["addresses"]
    return wait(ready)[0]

def get(url):
    with http.urlopen(url,timeout=15) as r:
        return r.read()

def shutdown(home):
    run(home,"node","stop")
    next(p for h,p in reversed(nodes) if h==home).wait(timeout=5)

def expect_gone(url, reason=None):
    try:
        get(url)
        raise AssertionError("unexpected playback access")
    except HTTPError as e:
        assert e.code==410
        if reason:
            assert e.headers.get("x-ptvr-reason") == reason, e.headers

def metered(home, *args):
    # Exercise the paid internet protocol while keeping tests on loopback.
    return launch(home, "--meter-loopback", *args)

def main(root):
    help_text = sp.check_output([BIN, "watch", "--help"], text=True)
    assert "--player" not in help_text
    pub,relay,v1,v2 = [root/i for i in ("pub","relay","viewer1","viewer2")]
    a = metered(pub,"--test-credit","100MB")
    if os.name=="posix":
        for item in (pub,pub/"identity.key",pub/"api.json",pub/"node.sqlite"):
            assert item.stat().st_mode & 0o077 == 0, item
    for _ in range(2):
        capture=run(pub,"stream","start","--title","Stop test","--test-pattern","--width","960","--confirm-live")
        assert run(pub,"status")["capture_id"]==capture["id"]
        assert run(pub,"stream","stop")["stopped"]
        assert not run(pub,"status")["capture"]
        assert not any(p.is_dir() for p in pub.iterdir())
    api = json.loads((pub/"api.json").read_text())
    for headers in [{},{"Authorization":"Bearer "+api["token"],"Origin":"http://example.invalid"}]:
        req=http.Request(f'http://127.0.0.1:{api["port"]}/api',data=b'{"op":"status"}',headers={"Content-Type":"application/json",**headers})
        try:
            http.urlopen(req,timeout=4)
            raise AssertionError("admin request should have been rejected")
        except HTTPError as err:
            assert err.code == 401
    b = metered(relay,"--relay","--peer",a)
    metered(v1,"--peer",b)
    metered(v2,"--peer",b)
    assert len(run(v1,"status")["peers"])==1
    run(pub,"wallet","nickname","FerryCam")
    stream = run(pub,"stream","start","--title","Harbour","--description","Test crossing","--tag","Toronto","--test-pattern","--width","960","--mbps","1","--projection","180","--layout","sbs-lr","--confirm-live")["id"]
    assert not run(pub, "stream", "stop", "--capture", capture["id"])["stopped"]
    assert run(pub, "status")["capture_id"] == stream
    for active in [pub,relay]:
        assert not run(active,"node","stop","--if-idle")["stopping"]
    def live(h):
        rows=run(h,"search","FerryCam","--tag","toronto","--projection","180")["streams"]
        return rows and rows[0]["segments"]>=3
    wait(lambda:live(v1) and live(v2))
    assert not run(v1,"search","Toronto","--tag","tor")["streams"]
    def start(h,budget):
        info=run(h,"watch",stream,"--max-spend",budget,"--yes")
        assert info["layout"]=="sbs-lr" and info["title"]==("Harbour" if h in (v1,v2) else "Later")
        assert "player" not in info and run(h,"playback")==info
        status=run(h,"status")
        assert status["playback_id"]==info["session"] and "playlist" not in status
        return info["playlist"]
    url=start(v1,"1B")
    assert not run(v1,"node","stop","--if-idle")["stopping"]
    old = run(v1, "status")["playback_id"]
    url = start(v1, "1B")
    assert not run(v1, "close", "--session", old)["closed"]
    expect_gone(url.rsplit("/",1)[0]+"/player")
    before=run(v1,"status")["downloaded"]
    path=url.rsplit("/",1)[0]+"/"
    parts=[x for x in get(url).decode().splitlines() if x.endswith(".m4s")]
    expect_gone(path+parts[-1], "limit")
    assert run(v1,"status")["downloaded"]==before
    expected=0
    for viewer in [v1,v2]:
        url=start(viewer,"20MB")
        base=url.rsplit("/",1)[0]+"/"
        init=get(base+"init.mp4")
        data=get(base+parts[-1])
        assert get(base+parts[-1])==data
        expected+=len(data)
        sp.run(["ffmpeg","-loglevel","error","-xerror","-i","pipe:0","-map","0:v","-map","0:a","-f","null","-"],input=init+data,timeout=10,check=True)
        run(viewer,"close")
        expect_gone(base+parts[-1])
    balance=run(relay,"wallet","balance","--publisher",a.split("/")[-1])["test_bytes"]
    assert balance==100000000+expected,(balance,expected)
    s=run(relay,"status")
    assert s["cache_hits"]>=2
    print(f"PASS relay-only path, two viewers, signed settlement of {expected} bytes, {s['cache_hits']} cache hits, FFmpeg audio and video decode")
    assert run(pub,"stream","stop")["stopped"]
    assert not run(pub,"status")["capture"]
    assert not any(p.is_dir() for p in pub.iterdir())
    wait(lambda: not run(v1,"stream","list")["streams"])
    print("PASS stop propagation and directory eviction")

    # Restart the publisher with no new identity grants. The receiver models
    # the Quest node using the same Rust wire protocol, without an Android UI.
    for h in [v1,v2,relay,pub]:
        shutdown(h)
    new_addr=metered(pub,"--test-credit","0B")
    issuer=new_addr.split("/")[-1]
    assert issuer==a.split("/")[-1]
    metered(relay,"--relay","--peer",new_addr)
    receiver=root/"headset"
    metered(receiver,"--peer",new_addr)
    device=run(receiver,"status")["wallet"]
    wait(lambda: all(issuer in run(home,"status")["peers"] for home in [receiver,relay]))
    def funds(h):
        return run(h,"wallet","balance","--publisher",issuer)["test_bytes"]
    assert funds(receiver)==0 and funds(relay)==balance
    stream=run(pub,"stream","start","--title","Later","--test-pattern","--width","960","--mbps","1","--projection","180","--layout","sbs-lr","--confirm-live")["id"]
    wait(lambda: any(s["segments"]>=3 for s in run(receiver,"search","Later")["streams"]))
    url=start(receiver,"1MB")
    target=url.rsplit("/",1)[0]+"/"+[x for x in get(url).decode().splitlines() if x.endswith(".m4s")][-1]
    expect_gone(target, "credit")
    assert run(receiver, "status")["remaining"] == 1_000_000, "refused grant consumed session budget"
    for _ in range(2):
        r=run(relay,"wallet","allocate","--publisher",issuer,"--to",device,"--total",str(expected)+"B","--yes")
        assert r["test_bytes"]==balance-expected
    assert funds(receiver)==expected
    shutdown(relay)
    url=start(receiver,"1MB")
    target=url.rsplit("/",1)[0]+"/"+[x for x in get(url).decode().splitlines() if x.endswith(".m4s")][-1]
    paid=get(target)
    assert 0 < len(paid) <= expected and funds(receiver)==expected-len(paid)
    # Reopening a paid fragment uses its original receipt, even with a tiny
    # new budget. Neither the wallet nor the new session pays twice.
    retry=start(receiver,"1B")
    again=retry.rsplit("/",1)[0]+"/"+target.rsplit("/",1)[-1]
    assert get(again)==paid and run(receiver,"status")["remaining"]==1
    assert funds(receiver)==expected-len(paid)
    print("PASS refused grants preserve session budget and paid replays never charge twice")
    print("PASS API authentication, zero-credit refusal, persisted earnings, retry-safe allocation and playback with relay offline")

def disposable(test):
    with TemporaryDirectory() as tmp:
        try:
            test(Path(tmp))
        finally:
            for home,p in reversed(nodes):
                if p.poll() is None:
                    try:
                        run(home,"node","stop")
                        p.wait(timeout=4)
                    except (sp.SubprocessError, ValueError):
                        p.terminate()
                        p.wait(timeout=4)
            nodes.clear()

if __name__=="__main__":
    disposable(main)
