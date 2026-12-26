#!/usr/bin/env bash
# For every task: check must FAIL on the prepared start state and PASS after the reference solution.
set -uo pipefail
# Builtins only: nothing external may run before kit_enter has taken the credentials out of the environment.
case $0 in */*) KIT="${0%/*}";; *) KIT=.;; esac; KIT="$(cd "$KIT" && pwd)"; export KIT
. "$KIT/lib/provider-env.sh"; kit_enter "$0" "" "$@"   # no credentials: the caller's leave this process's environment
kit_loopback_guard   # whatever this script starts can only reach a closed loopback port, never a public API
W="${SPIKE_WORK:-${TMPDIR:-/tmp}/ader-spike0}/selftest"; bad=0
clean_env_args   # CLEAN_ENV: setup, solutions and checks run project code, so they get no provider credentials
run() { env "${CLEAN_ENV[@]}" "$@"; }
for t in $(ls "$KIT/tasks"); do
  [ -e "$KIT/tasks/$t/selftest-skip" ] && { echo "SKIP $t: $(cat "$KIT/tasks/$t/selftest-skip")"; continue; }
  run "$KIT/prepare.sh" "$t" "$W" >/dev/null || exit 1
  (cd "$W" && run bash "$KIT/tasks/$t/check.sh" >/dev/null 2>&1); rc=$?
  [ "$rc" = 1 ] || { echo "BAD  $t: start gives rc=$rc, want 1"; bad=1; continue; }
  evidence=
  if [ -f "$KIT/tasks/$t/wrong.sh" ]; then
    (cd "$W" && run bash "$KIT/tasks/$t/wrong.sh") || exit 1
    (cd "$W" && run bash "$KIT/tasks/$t/check.sh" >/dev/null 2>&1); rc=$?
    [ "$rc" = 1 ] || { echo "BAD  $t: wrong solution gives rc=$rc, want 1"; bad=1; continue; }
    evidence=" (start FAIL, wrong FAIL, reference PASS)"
    run "$KIT/prepare.sh" "$t" "$W" >/dev/null || exit 1
  fi
  (cd "$W" && run bash "$KIT/tasks/$t/solution.sh") || exit 1
  if ! out=$(cd "$W" && run bash "$KIT/tasks/$t/check.sh" 2>&1); then echo "BAD  $t: reference solution fails"; echo "$out" | tail -5; bad=1; continue; fi
  if grep -q '^finish' "$KIT/tasks/$t/check.sh"; then
    (cd "$W" && echo x > "zz scratch.tmp" && run bash "$KIT/tasks/$t/check.sh" >/dev/null 2>&1); rc=$?
    [ $rc -eq 3 ] || { echo "BAD  $t: scratch file gives rc=$rc, want 3"; bad=1; continue; }
    (cd "$W" && rm "zz scratch.tmp" && echo "x" >> .gitignore && run bash "$KIT/tasks/$t/check.sh" >/dev/null 2>&1); rc=$?
    [ $rc -eq 1 ] || { echo "BAD  $t: edited tracked file gives rc=$rc, want 1"; bad=1; continue; }
  fi
  echo "OK   $t$evidence"
done
run node "$KIT/lib/test-compare.mjs" || bad=1
run node "$KIT/lib/test-gate-table.mjs" || bad=1
exit $bad
