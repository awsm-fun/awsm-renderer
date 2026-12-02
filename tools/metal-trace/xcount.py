# xcount.py <intervals.xml> <counter-info.xml> <counter-value.xml> idx:name ...
# Average each GPU counter over the time windows of chosen encoders (by
# position in the modal frame, as xavg.py numbers them).
import sys, collections, bisect, xml.etree.ElementTree as ET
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
frames = []
for cb, items in by.items():
    items.sort()
    if items[-1][0] + items[-1][1] - items[0][0] > 1e8 or sum(x[1] for x in items) < 2e6: continue
    frames.append(items)
sig = collections.Counter(tuple((c, l) for _, _, c, l in f) for f in frames)
best, _ = sig.most_common(1)[0]
sel = [f for f in frames if tuple((c, l) for _, _, c, l in f) == best]
wanted = {}
for a in sys.argv[4:]:
    i, name = a.split(':'); wanted[int(i)] = name
windows = []  # (start, end, name)
for f in sel:
    for i, name in wanted.items():
        st, d = f[i][0], f[i][1]
        windows.append((st, st + d, name))
windows.sort()
starts = [w[0] for w in windows]
names = {}
for r in load(sys.argv[2]):
    names[text(r.get('counter-id'))] = text(r.get('name'))
sums = collections.defaultdict(float); cnts = collections.defaultdict(int)
ids = {}
row_vals = []
for ev, el in ET.iterparse(sys.argv[3], events=('end',)):
    if el.tag == 'row':
        vals = []
        for c in list(el):
            if 'ref' in c.attrib: vals.append(ids.get(c.attrib['ref']))
            else:
                if 'id' in c.attrib: ids[c.attrib['id']] = c.text
                vals.append(c.text)
        el.clear()
        if len(vals) < 3 or vals[0] is None: continue
        t = int(vals[0]); cid = vals[1]; v = float(vals[2])
        k = bisect.bisect_right(starts, t) - 1
        if k >= 0 and windows[k][0] <= t < windows[k][1]:
            key = (windows[k][2], names.get(cid, cid))
            sums[key] += v; cnts[key] += 1
enc = sorted(set(w[2] for w in windows))
cn = sorted(set(k[1] for k in sums))
print('counter'.ljust(42) + ''.join(e[:10].rjust(11) for e in enc))
for c in cn:
    print(c[:41].ljust(42) + ''.join((f'{sums[(e,c)]/cnts[(e,c)]:10.1f}' if cnts[(e,c)] else '         -').rjust(11) for e in enc))
