#!/bin/bash
# heavy.sh run <who> <command...> | take <who> | drop <who> | who
# One build or headless game at a time on the owner's PC (0x101 crashes under load,
# and a game run beside a build gives wrong numbers). Run each cargo build/test/clippy
# and each headless run as `heavy.sh run <who> <command...>`; take ... drop is for
# scripts that hold the lock over several steps.
# The lock sits in the work folder, so every copy of this script shares it.
L="${XENON_WORK:?set XENON_WORK to the work folder (README.md)}/heavy.lock"
# game.exe is the game the launcher starts (the owner playing); game-*.exe a run from the work folder.
busy() { tasklist //FO CSV //NH | grep -qiE '"(game(-[^"]*)?|rustc|cargo)\.exe"'; }
# The owner line is "<who> <time> [pid]"; only `run` records a pid, the process that drops the lock.
gone() { # the holder's recorded process has exited, so nothing will drop the lock
  local pid
  pid=$(cut -d' ' -f3 "$L/owner" 2>/dev/null)
  case $pid in ''|*[!0-9]*) return 1 ;; esac   # no pid (a take), or an old line: never stale
  ! kill -0 "$pid" 2>/dev/null
}
one_word() { case $1 in ''|*[[:space:]]*) echo "heavy.sh: <who> must be one word"; exit 2 ;; esac; }
take() { # take <who> [pid]
  local told=
  # mkdir is atomic: one winner. Signals wait until the owner line is written, so an
  # interrupted run can always drop what it took.
  until (trap '' INT TERM HUP; mkdir "$L" 2>/dev/null && echo "$1 $(date +%F_%T)${2:+ $2}" > "$L/owner"); do
    if [ -z "$told" ] && gone; then
      echo "heavy.sh: waiting on a stale lock: $(cat "$L/owner"), whose process is gone; heavy.sh who" >&2
      told=1
    fi
    sleep 20
  done
  while busy; do sleep 20; done      # a job outside the lock is still running
}
drop() {
  [ "$(cut -d' ' -f1 "$L/owner" 2>/dev/null)" = "$1" ] && rm -rf "$L"
}
case $1 in
run)
  [ -n "$2" ] && [ -n "$3" ] || { echo "usage: heavy.sh run <who> <command...>"; exit 2; }
  one_word "$2"
  me="$2-$$"; shift 2                # a name of its own: a timed-out run never drops a sibling's lock
  trap 'drop "$me"' EXIT
  trap 'exit 130' INT TERM HUP       # exit, so the EXIT trap drops the lock
  take "$me" $$
  "$@" ;;                            # the script exits with the command's status
take)
  [ -n "$2" ] || { echo "usage: heavy.sh take <who>"; exit 2; }
  one_word "$2"
  take "$2" ;;
drop)
  drop "$2" ;;
who)
  if [ ! -d "$L" ]; then echo free
  elif gone; then echo "$(cat "$L/owner") STALE: its process is gone; heavy.sh drop $(cut -d' ' -f1 "$L/owner") clears it"
  else cat "$L/owner" 2>/dev/null || echo "taken, owner not written yet"
  fi ;;
*) echo "usage: heavy.sh run <who> <command...> | take|drop <who> | who"; exit 2 ;;
esac
