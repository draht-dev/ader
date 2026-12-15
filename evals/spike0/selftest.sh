#!/usr/bin/env bash
# For every task: check must FAIL on the prepared start state and PASS after the reference solution.
set -uo pipefail
KIT="$(cd "$(dirname "$0")" && pwd)"; export KIT; W="${SPIKE_WORK:-${TMPDIR:-/tmp}/ader-spike0}/selftest"; bad=0
. "$KIT/lib/provider-env.sh"; strip_args   # STRIP_ALL: setup, solutions and checks run project code, so no provider credentials
run() { env ${STRIP_ALL[@]+"${STRIP_ALL[@]}"} "$@"; }
for t in $(ls "$KIT/tasks"); do
  [ -e "$KIT/tasks/$t/selftest-skip" ] && { echo "SKIP $t: $(cat "$KIT/tasks/$t/selftest-skip")"; continue; }
  run "$KIT/prepare.sh" "$t" "$W" >/dev/null
  if (cd "$W" && run bash "$KIT/tasks/$t/check.sh" >/dev/null 2>&1); then echo "BAD  $t: check passes on start state"; bad=1; continue; fi
  (cd "$W" && run bash "$KIT/tasks/$t/solution.sh")
  if ! out=$(cd "$W" && run bash "$KIT/tasks/$t/check.sh" 2>&1); then echo "BAD  $t: reference solution fails"; echo "$out" | tail -5; bad=1; continue; fi
  if grep -q '^finish' "$KIT/tasks/$t/check.sh"; then
    (cd "$W" && echo x > "zz scratch.tmp" && run bash "$KIT/tasks/$t/check.sh" >/dev/null 2>&1); rc=$?
    [ $rc -eq 3 ] || { echo "BAD  $t: scratch file gives rc=$rc, want 3"; bad=1; continue; }
    (cd "$W" && rm "zz scratch.tmp" && echo "x" >> .gitignore && run bash "$KIT/tasks/$t/check.sh" >/dev/null 2>&1); rc=$?
    [ $rc -eq 1 ] || { echo "BAD  $t: edited tracked file gives rc=$rc, want 1"; bad=1; continue; }
  fi
  echo "OK   $t"
done
exit $bad
