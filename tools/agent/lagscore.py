import re, sys
# usage: lagscore.py t0 t1 log...   fps over [draw] windows ending in [t0, t1]
w = re.compile(r'\[\s*([\d.]+)\] \[draw\] ([\d.]+) s: (\d+) frames.*?drawer ([\d.]+) .*?textures ([\d.]+), submit.*?per frame: (\d+) draws.*?hashed ([\d.]+) MB.*?(\d+) evicted, .*?f16 \d+ \(([\d.]+) MB\)')
u = re.compile(r'\[\s*([\d.]+)\] frames .*speaker underflow (\d+) ms')
t0, t1 = float(sys.argv[1]), float(sys.argv[2])
for f in sys.argv[3:]:
    rows = []; und = []
    for l in open(f, encoding='utf-8', errors='replace'):
        m = w.search(l)
        if m:
            t = float(m.group(1))
            if t0 <= t <= t1:
                rows.append((t, float(m.group(2)), int(m.group(3)), float(m.group(4)), float(m.group(5)), int(m.group(6)), float(m.group(7)), int(m.group(8)), float(m.group(9))))
        m = u.search(l)
        if m: und.append((float(m.group(1)), int(m.group(2))))
    if not rows: print(f, 'no windows'); continue
    T = sum(r[1] for r in rows); N = sum(r[2] for r in rows)
    fps = [r[2]/r[1] for r in rows]
    lo = min(range(len(rows)), key=lambda i: fps[i])
    wa = lambda k: sum(r[k]*r[2] for r in rows)/N
    ua = [x for x in und if t0 <= x[0] <= t1]
    ug = (ua[-1][1]-ua[0][1]) if len(ua) > 1 else 0
    f16 = [r for r in rows if r[8] > 1]
    st = ' stall(f16>1MB) windows %d fps %.1f textures %.0f' % (len(f16), sum(r[2] for r in f16)/sum(r[1] for r in f16), sum(r[4]*r[2] for r in f16)/sum(r[2] for r in f16)) if f16 else ' stall none'
    print(f"{f.split('/')[-1]}: fps {N/T:.1f} win {len(rows)} under55 {sum(x<55 for x in fps)} lowest {fps[lo]:.1f}@{rows[lo][0]:.0f} drawer {wa(3):.1f} textures {wa(4):.1f} draws {wa(5):.0f} hashed {wa(6):.1f} evict/f {wa(7):.1f} underflow +{ug}ms" + st)
