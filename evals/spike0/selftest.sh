#!/usr/bin/env bash
# For every task: check must FAIL on the prepared start state and PASS after the reference solution.
set -uo pipefail
KIT="$(cd "$(dirname "$0")" && pwd)"; export KIT; W="${SPIKE_WORK:-${TMPDIR:-/tmp}/ader-spike0}/selftest"; bad=0
for t in $(ls "$KIT/tasks"); do
  "$KIT/prepare.sh" "$t" "$W" >/dev/null
  if (cd "$W" && bash "$KIT/tasks/$t/check.sh" >/dev/null 2>&1); then echo "BAD  $t: check passes on start state"; bad=1; continue; fi
  (cd "$W" && bash "$KIT/tasks/$t/solution.sh")
  if out=$(cd "$W" && bash "$KIT/tasks/$t/check.sh" 2>&1); then echo "OK   $t"; else echo "BAD  $t: reference solution fails"; echo "$out" | tail -5; bad=1; fi
done
exit $bad
