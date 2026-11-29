"""Scores route runs: batchscore.py <log>... For [draw] windows with 4500+
draws per frame: mean frames per window, window count, and the means of the
drawer, its submit, the submit thread's finish and submit, and the passes."""
import re
import sys

WIN = re.compile(r"\[draw\] ([\d.]+) s: (\d+) frames")
NUM = {
    "drawer": r"drawer ([\d.]+) =",
    "submit": r"submit ([\d.]+) \(groups",
    "finish": r"; finish ([\d.]+) and submit",
    "subthr": r"and submit ([\d.]+) on the submit thread",
    "draws": r"per frame: (\d+) draws",
    "rpass": r"(\d+) render passes",
    "cpass": r"(\d+) compute passes",
    "clpass": r"(\d+) clear passes",
}
ENDS = re.compile(r"ended by: ([^)]*)\)")

for f in sys.argv[1:]:
    total, heavy = 0, []
    for line in open(f, encoding="utf-8", errors="replace"):
        m = WIN.search(line)
        if not m or "ms per frame" not in line:
            continue
        total += int(m.group(2))
        v = {k: float(x.group(1)) for k, p in NUM.items() if (x := re.search(p, line))}
        v["frames"] = int(m.group(2)) * 5.0 / float(m.group(1))
        e = ENDS.search(line)
        if e:
            for part in e.group(1).split(", "):
                name, n = part.rsplit(" ", 1)
                v["end " + name] = float(n)
        if v.get("draws", 0) >= 4500:
            heavy.append(v)
    if not heavy:
        print(f"{f}: total {total} frames, no heavy windows")
        continue
    keys = sorted({k for v in heavy for k in v}, key=lambda k: (k.startswith("end"), k))
    mean = {k: sum(v.get(k, 0) for v in heavy) / len(heavy) for k in keys}
    parts = " ".join(f"{k}={mean[k]:.1f}" for k in keys)
    print(f"{f}: total {total} frames, heavy windows {len(heavy)}: {parts}")
