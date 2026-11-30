#!/bin/bash
# usage: g9run.sh <tag> <exe in the work folder>: one headless route run on
# a fresh copy of the save in data-test, after waiting for no game.exe or game-*.exe,
# plus a once-a-second per-thread CPU log (r-g9-<tag>.cpu.csv).
set -u
W="${XENON_WORK:?set XENON_WORK to the work folder (README.md)}"
S="$W/agent-tools"                  # the save copy and press scripts stay local
T="$(cd "$(dirname "$0")" && pwd)"  # this folder: the sampler and scorers
: "${XENON_FFMPEG_DIR:?set XENON_FFMPEG_DIR to the LGPL FFmpeg bin folder (README.md)}"
[ -f "$W/$2" ] || { echo "$2 is not in the work folder"; exit 2; }
echo "$1: running $2, file time $(date -r "$W/$2" '+%F %T')"   # a result is about this binary only
while tasklist //FO CSV //NH | grep -qiE '"game(-[^"]*)?\.exe"'; do sleep 60; done
sleep 30
rm -rf "$W/data-test/content" "$W/data-test/profile"
cp -r "$S/save-backup/content" "$S/save-backup/profile" "$W/data-test/"
python -I "$T/threadcpu.py" "$(basename "$2")" "$W/r-g9-$1.cpu.csv" &
SAMPLER=$!
cd "$W" && timeout 400 "./$2" --exe default_patched.xex --game game --update update --data data-test --render --seconds 150 --press "$(cat "$S/press-drive-save.txt")" > "r-g9-$1.log" 2>&1
echo "$1 exit $?; validation/panic lines: $(grep -a -ciE 'validation|panicked' "r-g9-$1.log")"
# The sampler waits forever for a game that never started; stop it so drop runs.
kill $SAMPLER 2>/dev/null
wait $SAMPLER 2>/dev/null
python -I "$T/batchscore.py" "r-g9-$1.log"
python -I "$T/g9score.py" "r-g9-$1.log"
