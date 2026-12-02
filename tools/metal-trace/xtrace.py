import sys, xml.etree.ElementTree as ET, collections
def load(path):
    root = ET.parse(path).getroot()
    # Every element with an id, wherever it is nested: refs can point into
    # another row's sub-elements (a process inside a thread, for one).
    ids = {el.attrib['id']: el for el in root.iter() if 'id' in el.attrib}
    rows = []
    for node in root.iter('node'):
        schema = node.find('schema')
        if schema is None:
            continue
        cols = [c.findtext('mnemonic') for c in schema.findall('col')]
        for row in node.findall('row'):
            vals = {}
            for col, el in zip(cols, list(row)):
                if 'id' in el.attrib: ids[el.attrib['id']] = el
                if 'ref' in el.attrib: el = ids.get(el.attrib['ref'], el)
                vals[col] = el
            rows.append(vals)
    return rows
def pid_of(row):
    # Metal System Trace records every process's GPU work, whatever the
    # attached PID: filter rows to one process with this.
    fmt = text(row.get('process'))
    if fmt.endswith(')') and '(' in fmt:
        return fmt.rsplit('(', 1)[1][:-1]
    return ''
def load_pid(path, pid):
    rows = load(path)
    return [r for r in rows if not pid or pid_of(r) == str(pid)]
def text(el):
    if el is None: return ''
    return el.attrib.get('fmt', el.text or '')
if __name__ == '__main__':
    rows = load(sys.argv[1])
    agg = collections.defaultdict(lambda: [0, 0])
    total = collections.defaultdict(int)
    frames = set()
    for r in rows:
        d = int((r.get('duration').text or '0')) if r.get('duration') is not None else 0
        ch = text(r.get('channel-name'))
        lab = text(r.get('event-label'))
        sub = text(r.get('channel-subtitle'))
        depth = text(r.get('event-depth'))
        fr = text(r.get('frame-number'))
        frames.add(fr)
        key = (ch, depth, lab[:70], sub[:50])
        agg[key][0] += d; agg[key][1] += 1
        if depth == '0': total[ch] += d
    print('frames', len(frames), 'rows', len(rows))
    print('top-level per channel (ms over capture):', {k: round(v/1e6,1) for k, v in total.items()})
    for k, (d, n) in sorted(agg.items(), key=lambda x: -x[1][0])[:45]:
        print(f'{d/1e6:9.1f} ms  n={n:5d}  {k}')
