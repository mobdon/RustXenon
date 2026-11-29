# Agent tools

Scripts the agent sessions use on the owner's Windows PC (Git Bash and
Python 3): one heavy job at a time, headless game runs, and scores from the
run logs. Nothing here is game data. The built games, the save copy and the
input scripts stay in the local work folder, outside git.

Set two variables once, for example with `setx`, then open a new shell:

- `XENON_WORK`: the local work folder. It holds the built games, `data-test/`,
  `agent-tools/save-backup/` and the `agent-tools/press-*.txt` input scripts.
  `heavy.lock` lives there too, so every copy of `heavy.sh` shares one lock.
- `XENON_FFMPEG_DIR`: the LGPL FFmpeg `bin` folder, built by `tools/ffmpeg-lgpl/build.sh`.

| Script | What it does |
|---|---|
| `heavy.sh take <who>`, `drop <who>`, `who` | The one-job lock. Wrap every cargo build, test or clippy and every headless game run in `take` ... `drop`. `take` also waits for a cargo, rustc or game process started outside the lock. |
| `g9run.sh <tag> <exe>` | The standard headless route run: 150 s from the save on a fresh `data-test`, with a per-thread CPU log, then both scorers. Writes `r-g9-<tag>.log` and `.cpu.csv` in the work folder. |
| `lagrun.sh <tag> <exe> <press file> <seconds> <window\|render> <save\|empty> [args]` | A run with any input script, length and mode, on `data-test` only. Refuses while the owner is playing. |
| `threadcpu.py <image> <out.csv>` | Waits for the process, then logs every thread's CPU time once a second. |
| `batchscore.py <log>...` | Means of the drawer, submit and pass counts over the heavy `[draw]` windows (4500+ draws per frame). |
| `g9score.py <log>...` | CPU ms per frame of each thread over the heavy windows, from the run's `.cpu.csv`. |
| `lagscore.py <t0> <t1> <log>...` | fps, the slowest window, and texture, hash and eviction means between two times. |

`<exe>` is a path inside the work folder (for example `game-base.exe`).
`<press file>` is a path inside the work folder (for example
`agent-tools/press-real.txt`) or an absolute path.

Example, from the repository root:

```sh
tools/agent/heavy.sh take me
tools/agent/g9run.sh base game-base.exe
tools/agent/heavy.sh drop me
```
