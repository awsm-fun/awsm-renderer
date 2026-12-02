import sys, collections, statistics
sys.path.insert(0, sys.argv[0].rsplit('/',1)[0])
from xtrace import load, load_pid, text
rows = load_pid(sys.argv[1], sys.argv[3] if len(sys.argv) > 3 else None)
# Frames only while the GPU ran at its Maximum performance state (a capture
# can catch it clocked down, which inflates every pass).
maxwin = []
if len(sys.argv) > 2:
    for r in load(sys.argv[2]):
        d = int(r['duration'].text) if r.get('duration') is not None and r['duration'].text else 0
        if text(r.get('gpu-performance-state')) != 'Maximum' and d > 5e5:
            st = int(r['start'].text); maxwin.append((st, st + d))
def at_max(a, b):  # overlaps no lower-clocked stretch
    return not any(s < b and a < e for s, e in maxwin)
by = collections.defaultdict(list)
for r in rows:
    if text(r.get('event-depth')) != '0': continue
    cb = text(r.get('cmdbuffer-id'))
    if cb in ('0x0', ''): continue
    lab = text(r.get('event-label')).split('(')[0].strip().replace('Command Buffer 0:', '')
    by[cb].append((int(r['start'].text), int(r['duration'].text), text(r.get('channel-name')), lab))
frames = []
for cb, items in by.items():
    items.sort()
    span = items[-1][0] + items[-1][1] - items[0][0]
    if span > 1e8: continue
    total = sum(x[1] for x in items)
    if total < 2e6: continue  # not a scene frame
    if not at_max(items[0][0], items[-1][0] + items[-1][1]): continue
    frames.append(items)
# signature = sequence of (channel, label); keep the most common
sig = collections.Counter(tuple((c, l) for _, _, c, l in f) for f in frames)
best, n = sig.most_common(1)[0]
sel = [f for f in frames if tuple((c, l) for _, _, c, l in f) == best]
totals = [sum(x[1] for x in f) / 1e6 for f in sel]
def p10(xs):
    xs = sorted(xs); return xs[max(0, int(len(xs) * 0.1) - 1)]
print(f'frames {len(frames)}, matching {n}; total GPU per frame: median {statistics.median(totals):.2f} ms, p10 {p10(totals):.2f} (min {min(totals):.2f})')
for i, (c, l) in enumerate(best):
    ds = [f[i][1] / 1e6 for f in sel]
    med = statistics.median(ds)
    if med >= 0.05:
        print(f'  [{i:2d}] {med:6.2f} ms  p10 {p10(ds):6.2f}  {c:9s} {l}')
