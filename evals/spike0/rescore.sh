#!/usr/bin/env bash
# Re-score recorded runs with the current check.sh files by replaying each run's saved diff.
#   ./rescore.sh results/<run>/ [...]
# Writes <id>.recheck and results.tsv.rescored (pass column = PASS | SCRATCH | FAIL | NOAPPLY | NODIFF).
# Exits 1 if a strict verdict changes: recorded PASS must stay PASS, recorded FAIL may become FAIL or
# SCRATCH, recorded SCRATCH must stay SCRATCH.
set -uo pipefail
KIT="$(cd "$(dirname "$0")" && pwd)"; export KIT; W="${SPIKE_WORK:-${TMPDIR:-/tmp}/ader-spike0}/rescore"; bad=0
for R in "$@"; do
  R="$(cd "$R" && pwd)"; IN="$R/results.tsv"; OUTF="$R/results.tsv.rescored"; head -1 "$IN" > "$OUTF"
  while IFS=$'\t' read -r task mode rep pass rest; do
    ID="$task.$mode.$rep"
    if [ ! -e "$R/$ID.diff" ]; then P=NODIFF
    else
      "$KIT/prepare.sh" "$task" "$W" >/dev/null </dev/null
      if [ -s "$R/$ID.diff" ] && ! (cd "$W" && git apply --whitespace=nowarn "$R/$ID.diff" </dev/null 2>"$R/$ID.recheck"); then P=NOAPPLY
      else (cd "$W" && env ADER_SESSION="$R/$ID.jsonl" ADER_AUDIT="$R/$ID.audit.jsonl" ADER_FINAL="$R/$ID.out" bash "$KIT/tasks/$task/check.sh" > "$R/$ID.recheck" 2>&1 </dev/null); case $? in 0) P=PASS;; 3) P=SCRATCH;; *) P=FAIL;; esac
      fi
    fi
    case "$pass/$P" in PASS/PASS|FAIL/FAIL|FAIL/SCRATCH|SCRATCH/SCRATCH) ;; *) echo "MISMATCH $R $ID: recorded $pass, rescored $P" >&2; bad=1;; esac
    [ "$P" = "$pass" ] || echo "$(basename "$R") $ID: $pass -> $P"
    printf '%s\t%s\t%s\t%s\t%s\n' "$task" "$mode" "$rep" "$P" "$rest" >> "$OUTF"
  done < <(tail -n +2 "$IN")
done
exit $bad
