#!/usr/bin/env bash
# Re-score recorded runs with the current check.sh files by replaying each run's saved diff.
#   ./rescore.sh results/<run>/ [...]
# Writes <id>.recheck and results.tsv.rescored (pass column = PASS | SCRATCH | FAIL | NOAPPLY | NODIFF).
# Exits 1 if a strict verdict changes: recorded PASS must stay PASS, recorded FAIL may become FAIL or
# SCRATCH, recorded SCRATCH must stay SCRATCH.
set -uo pipefail
# Builtins only: nothing external may run before kit_enter has taken the credentials out of the environment.
case $0 in */*) KIT="${0%/*}";; *) KIT=.;; esac; KIT="$(cd "$KIT" && pwd)"; export KIT
. "$KIT/lib/provider-env.sh"; kit_enter "$0" "" "$@"   # no model, no credentials: the caller's leave this process's environment
W="${SPIKE_WORK:-${TMPDIR:-/tmp}/ader-spike0}/rescore"; bad=0
clean_env_args   # CLEAN_ENV: the task setup, git apply and the checks run project code, so they get no provider credentials
for R in "$@"; do
  R="$(cd "$R" && pwd)"; IN="$R/results.tsv"; OUTF="$R/results.tsv.rescored"; head -1 "$IN" > "$OUTF"
  while IFS= read -r line; do
    # Not `read -r a b c d rest`: it would strip an empty trailing field (budget_tokens of an unpriced row).
    IFS=$'\t' read -r task mode rep pass _ <<< "$line"; rest="$line"; for _ in 1 2 3 4; do rest="${rest#*$'\t'}"; done
    ID="$task.$mode.$rep"
    if [ ! -e "$R/$ID.diff" ]; then P=NODIFF
    else
      env "${CLEAN_ENV[@]}" "$KIT/prepare.sh" "$task" "$W" >/dev/null </dev/null
      if [ -s "$R/$ID.diff" ] && ! (cd "$W" && env "${CLEAN_ENV[@]}" git apply --whitespace=nowarn "$R/$ID.diff" </dev/null 2>"$R/$ID.recheck"); then P=NOAPPLY
      else (cd "$W" && env "${CLEAN_ENV[@]}" ${B4_MAX_WALL_S+B4_MAX_WALL_S="$B4_MAX_WALL_S"} ADER_SESSION="$R/$ID.jsonl" ADER_AUDIT="$R/$ID.audit.jsonl" ADER_FINAL="$R/$ID.out" bash "$KIT/tasks/$task/check.sh" > "$R/$ID.recheck" 2>&1 </dev/null); case $? in 0) P=PASS;; 3) P=SCRATCH;; *) P=FAIL;; esac
      fi
    fi
    case "$pass/$P" in PASS/PASS|FAIL/FAIL|FAIL/SCRATCH|SCRATCH/SCRATCH) ;; *) echo "MISMATCH $R $ID: recorded $pass, rescored $P" >&2; bad=1;; esac
    [ "$P" = "$pass" ] || echo "$(basename "$R") $ID: $pass -> $P"
    printf '%s\t%s\t%s\t%s\t%s\n' "$task" "$mode" "$rep" "$P" "$rest" >> "$OUTF"
  done < <(tail -n +2 "$IN")
done
exit $bad
