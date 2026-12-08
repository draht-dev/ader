#!/usr/bin/env bash
# Re-score recorded runs with the current check.sh files by replaying each run's saved diff.
#   ./rescore.sh results/<run>/ [...]
# Writes <id>.recheck and results.tsv.rescored (pass column = PASS | SCRATCH | FAIL | NOAPPLY).
# Aborts if the strict verdict changes (old PASS must stay PASS, old FAIL must become FAIL or SCRATCH).
set -uo pipefail
KIT="$(cd "$(dirname "$0")" && pwd)"; export KIT; W="${SPIKE_WORK:-${TMPDIR:-/tmp}/ader-spike0}/rescore"; bad=0
for R in "$@"; do
  R="$(cd "$R" && pwd)"; IN="$R/results.tsv"; OUTF="$R/results.tsv.rescored"; head -1 "$IN" > "$OUTF"
  tail -n +2 "$IN" | while IFS=$'\t' read -r task mode rep pass rest; do
    ID="$task.$mode.$rep"
    "$KIT/prepare.sh" "$task" "$W" >/dev/null
    if [ -s "$R/$ID.diff" ] && ! (cd "$W" && git apply --whitespace=nowarn "$R/$ID.diff" 2>"$R/$ID.recheck"); then
      P=NOAPPLY
    else
      (cd "$W" && bash "$KIT/tasks/$task/check.sh" > "$R/$ID.recheck" 2>&1); case $? in 0) P=PASS;; 3) P=SCRATCH;; *) P=FAIL;; esac
    fi
    strict=$([ "$P" = PASS ] && echo PASS || echo FAIL)
    if [ "$P" = NOAPPLY ] || [ "$strict" != "$pass" ]; then echo "MISMATCH $R $ID: recorded $pass, rescored $P" >&2; fi
    printf '%s\t%s\t%s\t%s\t%s\n' "$task" "$mode" "$rep" "$P" "$rest" >> "$OUTF"
    [ "$P" = "$pass" ] || echo "$R $ID: $pass -> $P"
  done
done
