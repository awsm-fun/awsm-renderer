# xtotal.py <trace.xml>...: whole-frame GPU time per capture, robust to frames
# that do not share one encoder sequence (Dawn splits a frame into a varying
# number of command buffers and encoders). A scene frame is a command buffer
# with 15+ encoders and 10+ ms; compare captures by median and p25.
import sys, collections, statistics
sys.path.insert(0, sys.argv[0].rsplit('/', 1)[0])
from xtrace import load, load_pid, text
import os
PID = os.environ.get('PID')  # only this process's GPU work (the trace holds every process's)
for path in sys.argv[1:]:
    rows=load_pid(path, PID); by=collections.defaultdict(list)
    for r in rows:
        if text(r.get('event-depth'))!='0': continue
        cb=text(r.get('cmdbuffer-id'))
        if cb in ('0x0',''): continue
        by[cb].append((int(r['start'].text),int(r['duration'].text)))
    tots=sorted(sum(d for _,d in it)/1e6 for it in by.values() if len(it)>=15 and sum(d for _,d in it)>10e6)
    encs=collections.Counter(len(it) for it in by.values() if len(it)>=15 and sum(d for _,d in it)>10e6)
    print(f"{path:14s} n={len(tots):3d} median {statistics.median(tots):6.2f} p10 {tots[len(tots)//10]:6.2f} p25 {tots[len(tots)//4]:6.2f}  encoders {dict(sorted(encs.items()))}")
