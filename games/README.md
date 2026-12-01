# Per-game hook files

This folder holds **only** short hook-address files. Everything else here is
ignored by git (see `DATA-RULES.md`).

## Layout

```
games/
  <sha256 of the executable, lowercase hex>/
    hooks.toml
```

The folder is named by the SHA-256 of the exact executable it applies to.
No game titles, publisher names or character names appear anywhere: not in
the folder name, not in the file, not in comments.

## `hooks.toml`

Only what the build needs and what we found ourselves: guest addresses with
neutral role names.

```toml
# Executable hash, repeated so a renamed folder is caught.
sha256 = "<64 hex chars>"

[hooks]
# role name          = guest address
main_loop_tick       = 0x82000000
file_open            = 0x82000100
start_in_world       = 0x82000200

[data]
# role name          = guest address of a piece of the game's data
frame_counter        = 0x82f00000

[functions]
# Function starts that analysis missed.
extra = [0x82000300]
# Functions whose end analysis gets wrong: [start, end).
bounds = [{ start = 0x82000400, end = 0x82000440 }]

# A jump table analysis missed or read wrongly, keyed by its bctr.
[[jump_tables]]
bctr = 0x82000500
targets = [0x82000510, 0x82000520]
default = 0x82000530

# Data inside a code section: never treated as instructions.
[[not_code]]
start = 0x82000600
end = 0x82000700

# Pixel shader constants set when the player turns `[draw] distance_blur`
# off: the shader's hash (16 hex digits), the pixel constant (0..=255) and
# the value it gets in every draw with that shader.
[[draw.no_distance_blur]]
ps = "0123456789abcdef"
c = 211
value = [0.0, 0.0, 0.0, 0.0]
```

Every hook address is also registered as a function start. A `[data]`
address is not: it names data the host reads or writes at run time, or a
place in code it compares with, such as where a call returns. Unknown keys are
an error, so a typo is caught. `xenon-recomp scan` prints the SHA-256 and
picks this file up from `games/<sha256>/hooks.toml` by itself.

The SHA-256 is of the executable **as loaded**: when a title update is
applied, that is the patched executable (plain header plus decoded image),
not the file on disc.

Role names describe what a function does (`file_open`, `frame_end`), never
what it is called in a particular game.

### setjmp and longjmp

A game whose C library longjmps (a script machine's error handling, for
example) needs both roles, or a longjmp returns to the wrong place:

```toml
[hooks]
# The C library's setjmp: functions that call it are built to resume after
# a longjmp.
setjmp  = 0x82000800
# The C library's longjmp: built as the runtime's unwind back to the frame
# of the setjmp call.
longjmp = 0x82000900
```

Name both or neither; one alone is an error. Both are read when the game is
built, so adding or changing them needs `xenon-recomp build` again, which
prints how many setjmp callers it built. The build finds the callers itself:
every function with a direct `bl` to `setjmp` before its last instruction.
A setjmp reached any other way (through a function pointer, as a tail call
or a conditional call) gets no record, and a longjmp to its buffer stops
the game with the buffer and the caller.

setjmp saves r1, r13–r31, f14–f31, v64–v127, CR and LR into the buffer at
r3 and returns 0; longjmp loads them back, sets r3 from r4 (1 for 0) and
ends with `blr`. Only the console C library's buffer layout is supported:
f14–f31 at 0x00, r1 at 0x90, r13–r31 at 0x98, CR at 0x130, LR at 0x134, a
type word at 0x138 that must be 0, and v64–v127 at 0x140, 0x540 bytes in
all. A library with another layout stops at its first setjmp.

### Error reports

Two optional roles log a title's own error text before it runs, so a run
that stops at a debug break says why:

```toml
[hooks]
# A library's assert and error report: (object, type, id, message, source
# file, line). Logged as [game error], then runs as before.
error_report = 0x82000a00
# The script machine's runtime error: (state, printf-style message, ...).
# Logged as [script error], then runs as before.
script_error = 0x82000b00
```

Each is wrapped at run time. Like every hook address it is also a function
start, so run `xenon-recomp build` again after adding one.

### Finding a game's distance blur

Without a `[[draw.no_distance_blur]]` entry the launcher's "Distance blur"
switch does nothing for that game (the log says so). To add one:

1. Capture a frame with far blur: run the game with
   `--capture <dir> --capture-at <second> --capture-bundle` (without
   `--capture-at` the frame at second 20 is taken). The bundle is written
   under `<dir>`.
2. Find the draw that blurs far scenery, usually one of the last full-screen
   draws: `replay_frame <bundle> out.png <lo> <hi>` leaves draws out; halve
   the range until the far blur goes away.
3. Replay twice with `XENON_TEXTURE_LOG=all`: once whole, once with only
   that draw left out (`replay_frame <bundle> out.png <n> <n>`). The log has
   one `texture log: ps <hash> ...` line per shader and texture of the whole
   replay, not per draw; the lines missing from the second run name the
   draw's pixel shader. When none goes missing (another draw uses the same
   shader and texture), try each listed hash in step 4.
4. Replay with `XENON_PS_CONSTANTS=<hash>:c<n>=<x>,<y>,<z>,<w>` (entries
   joined by `;`) until far scenery is sharp and nothing else changes, then
   write the entry here.
5. Look for other versions of the same pass: a game can switch between
   several composites by scene. In the pipeline manifest
   (`<data>\pipeline-cache\manifest\*.jsonl`, after some play) find keys
   with the same vertex shader, a `RectList` draw, the same output format
   and no depth; check that each one's code reads the same constant the
   same way, and give each its own entry.

The hash is of the shader's code, so it holds for every run of the same
executable.

## Regression tests

A game-level test is a folder under the game's hash. Only `test.toml` is
tracked; everything else there is ignored by git.

```
games/<sha256>/
  tests/
    <test name>/
      test.toml          in git: input script, frames, tolerance
      expected/          local only: frame-<N>.png, game pixels
```

```toml
# Controller script, passed to the program as --press.
input = "5000:start,9000:a"
# Presented frames to capture and compare, counting from 1.
frames = [300, 600]
# Optional: extra program arguments, and a time limit (default 300 s).
args = []
timeout_secs = 300

# Required. Runs with several guest threads are not exactly repeatable.
[tolerance]
channel = 8               # a pixel matches if R, G and B each differ by at most this
max_bad_fraction = 0.001  # the frame passes if at most this fraction of pixels do not match
```

Unknown keys are an error. Run the tests headless with

```sh
xenon-regress --program <built game> games/<sha256>/tests -- <program args>
```

The first run with `--bless` saves the actual frames as the expected ones
(look at them first). Each run prints PASS or FAIL per frame and writes, under
`runs/regress/<test name>/`, the actual frames, `frame-<N>.sheet.png`
(expected, actual and difference side by side, bad pixels in red) and
`frame-<N>.blink.png` (an animated PNG that flips between expected and
actual). See `crates/regress` for the program contract.
