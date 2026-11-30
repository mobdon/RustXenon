#!/bin/bash
# usage: lagrun.sh <tag> <exe> <press file> <seconds> <window|render> <save|empty> [extra args...]
# Runs against data-test only; restores data-test/content and profile first.
set -u
W="${XENON_WORK:?set XENON_WORK to the work folder (README.md)}"
S="$W/agent-tools"
# The launcher starts the owner's game as game.exe (older play builds were game-play.exe).
if tasklist //FO CSV //NH | grep -qiE '"game(-play)?\.exe"'; then echo "owner is playing; not running"; exit 3; fi
: "${XENON_FFMPEG_DIR:?set XENON_FFMPEG_DIR to the LGPL FFmpeg bin folder (README.md)}"
[ -f "$W/$2" ] || { echo "$2 is not in the work folder"; exit 2; }
echo "$1: running $2, file time $(date -r "$W/$2" '+%F %T')"   # a result is about this binary only
D="$W/data-test"
rm -rf "$D/content" "$D/profile"
mkdir -p "$D/content"
cp -r "$S/save-backup/profile" "$D/profile"
if [ "$6" = save ]; then cp -r "$S/save-backup/content/." "$D/content/"; fi
mode="--$5"
tag=$1; exe=$2; press=$3; secs=$4; shift 6
cd "$W" && timeout $((secs+120)) "./$exe" --exe default_patched.xex --game game --update update --data data-test $mode --seconds $secs --press "$(cat "$press")" "$@" > "r-$tag.log" 2>&1
echo "$tag exit $?; stops: $(grep -a -c 'STOP' r-$tag.log); validation: $(grep -a -ciE 'validation|panicked' r-$tag.log)"
