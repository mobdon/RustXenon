#!/bin/bash
# Self-check for heavy.sh in a throwaway lock folder, with tasklist stubbed so no real
# build counts as busy. Prints one ok/FAIL line per check; exits 1 on any FAIL.
set -u
H="$(cd "$(dirname "$0")" && pwd)/heavy.sh"
t=$(mktemp -d) && trap 'rm -rf "$t"' EXIT
mkdir "$t/bin" && printf '#!/bin/sh\n' > "$t/bin/tasklist" && chmod +x "$t/bin/tasklist"
export XENON_WORK="$t" PATH="$t/bin:$PATH"
failed=0
check() { # each check starts from a free lock, so one failure cannot hang the next
  rm -rf "$t/heavy.lock"
  if (eval "$2"); then echo "ok   $1"; else echo "FAIL $1"; failed=1; fi
}
who() { bash "$H" who; }
owner_field() { cut -d' ' -f"$1" "$XENON_WORK/heavy.lock/owner"; }
export -f owner_field

check "run passes on the command's exit status" 'bash "$H" run t sh -c "exit 7"; [ $? -eq 7 ]'
check "run drops the lock after a failed command" 'bash "$H" run t false; [ "$(who)" = free ]'
check "run drops the lock after a good command" 'bash "$H" run t true && [ "$(who)" = free ]'
check "run holds the lock under a name of its own" 'case $(bash "$H" run t bash -c "owner_field 1") in t-?*) ;; *) false;; esac'
check "run records the pid of a live process" 'x=$(bash "$H" run t bash -c "kill -0 \$(owner_field 3) && echo live"); [ "$x" = live ]'
check "drop under another name keeps the lock" 'bash "$H" take a; bash "$H" drop b; [ "$(who)" != free ]'
check "drop under the holder's name frees it" 'bash "$H" take a; bash "$H" drop a; [ "$(who)" = free ]'
sh -c 'exit 0' & dead=$!; wait $dead
check "who calls a holder whose process is gone stale" 'bash "$H" take a; echo "a 2026-01-01_00:00:00 $dead" > "$t/heavy.lock/owner"; case $(who) in *STALE*) ;; *) false;; esac'
check "a take holder without a pid is never stale" 'bash "$H" take a; case $(who) in *STALE*) false;; esac'
check "an old owner line with a two-word name is never stale" 'bash "$H" take a; echo "gpu mirror 2026-01-01_00:00:00" > "$t/heavy.lock/owner"; case $(who) in *STALE*) false;; esac'
check "a name with a space is refused" 'bash "$H" run "a b" true; [ $? -eq 2 ] && [ "$(who)" = free ]'
# a slow mkdir widens the gap between taking the lock and writing its owner line
mkdir "$t/slow" && printf '#!/bin/sh\n/usr/bin/mkdir "$@" && sleep 2\n' > "$t/slow/mkdir" && chmod +x "$t/slow/mkdir"
check "a run stopped while it takes the lock still drops it" 'PATH="$t/slow:$PATH" bash "$H" run t sleep 30 & p=$!; sleep 1; kill -TERM $p; wait $p; [ "$(who)" = free ]'
exit $failed
