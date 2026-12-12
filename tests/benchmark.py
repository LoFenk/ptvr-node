"""Short loopback throughput check. FFmpeg generates a moving 3840x1920 image."""
from concurrent.futures import ThreadPoolExecutor
import json
import os
import statistics
import subprocess
import time
from swarm import disposable, get, launch, nodes, run, wait

def bench(root):
    publisher,relay,left,right=[root/i for i in ("publisher","relay","a","b")]
    origin=launch(publisher,"--test-credit","1GB")
    edge=launch(relay,"--peer",origin,"--relay")
    relay_pid=nodes[-1][1].pid
    def rss():
        try:
            return round(int(subprocess.check_output(["ps","-p",str(relay_pid),"-o","rss="])) / 1024,1)
        except (OSError,ValueError,subprocess.CalledProcessError):
            return None
    idle=rss()
    for viewer in (left,right):
        launch(viewer,"--peer",edge)
    t0=time.monotonic()
    encoder=os.environ.get("PTVR_ENCODER","software")
    stream=run(publisher,"stream","start","--title","Benchmark","--projection","360",
        "--width","3840","--mbps","12","--encoder",encoder,"--test-pattern","--confirm-live")["id"]
    def ready(h):
        rows=run(h,"stream","list")["streams"]
        return rows and rows[0]["segments"]>=3
    wait(lambda: ready(left) and ready(right),35)
    urls=[run(h,"watch",stream,"--player","url","--max-spend","100MB","--yes")["playlist"] for h in (left,right)]
    paths=[u.rsplit("/",1)[0]+"/" for u in urls]
    samples=[]
    memory=[]
    first=0
    last=0
    total=0
    def next_part():
        parts=[]
        for url in urls:
            parts.append({int(line.split(".")[0]) for line in get(url).decode().splitlines() if line.endswith(".m4s")})
        both=sorted(seq for seq in parts[0]&parts[1] if seq>last)
        return both[0] if both else None
    with ThreadPoolExecutor(2) as pool:
        inits=list(pool.map(get,[p+"init.mp4" for p in paths]))
        assert inits[0]==inits[1]
        for _ in range(10):
            seq=wait(next_part,12)
            assert not last or seq==last+1
            start=time.monotonic()
            a,b=pool.map(get,[p+str(seq)+".m4s" for p in paths])
            samples.append(round(time.monotonic()-start,3))
            assert a==b
            if not last:
                first=round(time.monotonic()-t0,2)
                subprocess.run(["ffmpeg","-loglevel","error","-xerror","-i","pipe:0","-map","0:v","-map","0:a","-f","null","-"],input=inits[0]+a,check=True,timeout=12)
            last=seq
            total+=len(a)
            memory.append(rss())
    st=run(relay,"status")
    earned=run(relay,"wallet","balance","--publisher",origin.split("/")[-1])["test_bytes"]-1_000_000_000
    assert earned==total*2
    print(json.dumps(dict(encoder=encoder,first_clear_segment_s=first,segment_pair_s=samples,
        median_s=statistics.median(samples),encoded_mbps=round(8*total/20_000_000,3),relay_idle_sample_mib=idle,
        relay_active_samples_mib=memory,cache_hits=st["cache_hits"],earned_bytes=earned,
        upstream_bytes=st["downloaded"],forwarded_bytes=st["relayed"])))
if __name__=="__main__":
    disposable(bench)
