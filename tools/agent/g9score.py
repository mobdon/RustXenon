"""g9score.py <log>...: per run, from the log's [draw] windows and the
threadcpu.py CSV beside it (<log minus .log>.cpu.csv): total frames, heavy
windows (4500+ draws per frame) per 5 s, CPU ms per frame of guest-9 and
the busiest threads over the heavy windows and over the whole run, and the
last [draw] window's time (frames kept coming to the end?)."""
import bisect
import collections
import re
import sys

WIN = re.compile(r"\[\s*([\d.]+)\] \[draw\] ([\d.]+) s: (\d+) frames")
DRAWS = re.compile(r"per frame: (\d+) draws")

for f in sys.argv[1:]:
    wins = []
    for line in open(f, encoding="utf-8", errors="replace"):
        m = WIN.search(line)
        if m and "ms per frame" in line:
            d = DRAWS.search(line)
            wins.append((float(m.group(1)), float(m.group(2)), int(m.group(3)), int(d.group(1)) if d else 0))
    cpu = collections.defaultdict(list)
    for row in open(f[:-4] + ".cpu.csv"):
        t, name, ms = row.rstrip("\n").rsplit(",", 2)[0], row.rsplit(",", 2)[1], row.rsplit(",", 2)[2]
        cpu[name].append((float(t), float(ms)))

    def at(name, t):
        s = cpu[name]
        ts = [x[0] for x in s]
        i = bisect.bisect_left(ts, t)
        if i <= 0:
            return s[0][1]
        if i >= len(s):
            return s[-1][1]
        (t0, a), (t1, b) = s[i - 1], s[i]
        return a + (b - a) * (t - t0) / (t1 - t0)

    heavy = [w for w in wins if w[3] >= 4500]
    hf = sum(w[2] for w in heavy)
    total = sum(w[2] for w in wins)
    per_heavy = {n: sum(at(n, w[0]) - at(n, w[0] - w[1]) for w in heavy) / max(hf, 1) for n in cpu}
    span = (wins[0][0] - wins[0][1], wins[-1][0])
    per_all = {n: (at(n, span[1]) - at(n, span[0])) / max(total, 1) for n in cpu}
    top = sorted(per_heavy, key=lambda n: -per_heavy[n])[:6]
    print(f"{f}: total {total} frames, heavy {len(heavy)} windows, {hf / max(len(heavy), 1):.1f} heavy frames per 5 s, last window at {wins[-1][0]:.0f} s")
    print(f"  guest-9 ms/frame: heavy {per_heavy.get('guest-9', 0):.2f}, whole run {per_all.get('guest-9', 0):.2f}")
    print("  top threads ms/frame in heavy windows: " + ", ".join(f"{n} {per_heavy[n]:.2f}" for n in top))
