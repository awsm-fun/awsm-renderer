# xtimeline.py <intervals.xml> <counter-info.xml> <counter-value.xml> <encoder-index> <counter-name>...
# Prints chosen counters over time inside ONE window of the chosen encoder (a middle frame).
import sys, collections, xml.etree.ElementTree as ET
sys.path.insert(0, sys.argv[0].rsplit('/',1)[0])
from xtrace import load, text
rows = load(sys.argv[1])
by = collections.defaultdict(list)
for r in rows:
    if text(r.get('event-depth')) != '0': continue
    cb = text(r.get('cmdbuffer-id'))
    if cb in ('0x0', ''): continue
    lab = text(r.get('event-label')).split('(')[0].strip()
    by[cb].append((int(r['start'].text), int(r['duration'].text), text(r.get('channel-name')), lab))
frames = [sorted(v) for v in by.values()]
frames = [f for f in frames if f[-1][0]+f[-1][1]-f[0][0] < 1e8 and sum(x[1] for x in f) > 2e6]
sig = collections.Counter(tuple((c, l) for _, _, c, l in f) for f in frames)
best, _ = sig.most_common(1)[0]
sel = [f for f in frames if tuple((c, l) for _, _, c, l in f) == best]
f = sel[len(sel)//2]
idx = int(sys.argv[4]); st, d = f[idx][0], f[idx][1]
names = {text(r.get('counter-id')): text(r.get('name')) for r in load(sys.argv[2])}
want = set(sys.argv[5:])
samples = collections.defaultdict(dict)
ids = {}
for ev, el in ET.iterparse(sys.argv[3], events=('end',)):
    if el.tag != 'row': continue
    vals = []
    for c in list(el):
        if 'ref' in c.attrib: vals.append(ids.get(c.attrib['ref']))
        else:
            if 'id' in c.attrib: ids[c.attrib['id']] = c.text
            vals.append(c.text)
    el.clear()
    if len(vals) < 3 or vals[0] is None: continue
    t = int(vals[0])
    if st <= t < st + d:
        n = names.get(vals[1], vals[1])
        if n in want: samples[t][n] = float(vals[2])
print(f'window {d/1e6:.2f} ms, {len(samples)} sample times')
cols = sorted(want)
print('t(ms)  ' + ''.join(c[:16].rjust(17) for c in cols))
for t in sorted(samples):
    print(f'{(t-st)/1e6:6.2f} ' + ''.join((f'{samples[t][c]:.1f}' if c in samples[t] else '-').rjust(17) for c in cols))
