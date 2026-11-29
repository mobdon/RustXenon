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
| `heavy.sh run <who> <command...>` | The one-job lock around one command: waits for the lock, runs the command, and drops the lock when it ends, fails or is interrupted. Use it for every cargo build, test or clippy, quick re-checks included, and every headless game run. It exits with the command's status, so `heavy.sh run me cargo build ... && heavy.sh run me tools/agent/g9run.sh ...` stops on a failed build. The lock also waits for a cargo, rustc or game process started outside it. |
| `heavy.sh take <who>`, `drop <who>` | The same lock held over several steps of one script. Don't nest them: no `run` inside a `take` ... `drop` block, and no script that takes the lock itself started under `run`. Either waits for ever on its own lock. |
| `heavy.sh who` | Who holds the lock. `STALE` means the `run` that took it has exited without dropping it (its process was killed); `heavy.sh drop <name>` clears it once no job of theirs is left. After stopping any job, list what is left of it by command line (`Get-CimInstance Win32_Process \| ? CommandLine -match <script>`), and check `who` no longer names it. |
| `heavy-test.sh` | Self-check of `heavy.sh` in a throwaway lock folder (about 10 s). Run it after changing `heavy.sh`. |
| `g9run.sh <tag> <exe>` | The standard headless route run: 150 s from the save on a fresh `data-test`, with a per-thread CPU log, then both scorers. Writes `r-g9-<tag>.log` and `.cpu.csv` in the work folder. Its first line names the exe and its file time. |
| `lagrun.sh <tag> <exe> <press file> <seconds> <window\|render> <save\|empty> [args]` | A run with any input script, length and mode, on `data-test` only. Refuses while the owner is playing. Its first line names the exe and its file time. |
| `threadcpu.py <image> <out.csv>` | Waits for the process, then logs every thread's CPU time once a second. |
| `batchscore.py <log>...` | Means of the drawer, submit and pass counts over the heavy `[draw]` windows (4500+ draws per frame). |
| `g9score.py <log>...` | CPU ms per frame of each thread over the heavy windows, from the run's `.cpu.csv`. |
| `lagscore.py <t0> <t1> <log>...` | fps, the slowest window, and texture, hash and eviction means between two times. |

`<exe>` is a path inside the work folder (for example `game-base.exe`).
`<press file>` is a path inside the work folder (for example
`agent-tools/press-real.txt`) or an absolute path.

Example, from the repository root:

```sh
tools/agent/heavy.sh run me cargo test --no-fail-fast
tools/agent/heavy.sh run me tools/agent/g9run.sh base game-base.exe
```
