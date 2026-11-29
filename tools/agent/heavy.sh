#!/bin/bash
# heavy.sh take <who> | drop <who> | who
# One build or headless game at a time on the owner's PC (0x101 crashes under load,
# and a game run beside a build gives wrong numbers). Every job wraps each
# cargo build/test/clippy and each headless run in take ... drop.
# The lock sits in the work folder, so every copy of this script shares it.
L="${XENON_WORK:?set XENON_WORK to the work folder (README.md)}/heavy.lock"
busy() { tasklist //FO CSV //NH | grep -qiE '"(game-[^"]*|rustc|cargo)\.exe"'; }
case $1 in
take)
  [ -n "$2" ] || { echo "usage: heavy.sh take <who>"; exit 2; }
  until mkdir "$L" 2>/dev/null; do sleep 20; done   # mkdir is atomic: one winner
  echo "$2 $(date +%F_%T)" > "$L/owner"
  while busy; do sleep 20; done ;;                  # a job outside the lock is still running
drop)
  [ "$(cut -d' ' -f1 "$L/owner" 2>/dev/null)" = "$2" ] && rm -rf "$L" ;;
who)
  cat "$L/owner" 2>/dev/null || echo free ;;
*) echo "usage: heavy.sh take|drop <who> | who"; exit 2 ;;
esac
