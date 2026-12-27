#!/usr/bin/env bash
# The live A/B of draht-dev/ader#22 in one command: T9 (unused exports) with and without tools.code.*.
#   ./ab-code.sh <model[:level]> [repeats=3] [budget_usd=6.00]
#   modes ader (no code.*) and aderc (code.* over a graph that draht-tools builds in the workdir), <repeats> runs each.
# Prints the per-mode table (pass, turns, tokens, cost) and, per aderc run, how many code.* calls the model made on
# its own (the audit log's `function` entries; ader's prompt names code.* in the declarations and in one rule of the
# work style, the task does not).
# Needs ANTHROPIC_API_KEY (or ANTHROPIC_AUTH_TOKEN), the ader binary (see run.sh) and draht-tools.
set -uo pipefail
# Builtins only: nothing external may run before kit_enter has taken the credentials out of the environment.
case $0 in */*) KIT="${0%/*}";; *) KIT=.;; esac; KIT="$(cd "$KIT" && pwd)"; export KIT
. "$KIT/lib/provider-env.sh"; kit_enter "$0" "${1-}" "$@"   # the caller's credentials leave this process's environment first
MODEL="${1:?model, e.g. anthropic/claude-haiku-5-5:low}"; REPEATS="${2:-3}"; BUDGET="${3:-6.00}"
case $REPEATS in ''|*[!0-9]*|0) echo "repeats must be a positive integer" >&2; exit 2;; esac
MODEL_ENV=$(kit_provider_env_check "$MODEL") || { echo "ab-code: $MODEL_ENV; refusing to start without it" >&2; exit 1; }
RES="$(mktemp -d "${TMPDIR:-/tmp}/ader-code-ab.XXXXXX")"
echo "ab-code: $MODEL, $REPEATS repeat(s) x 2 modes on T9, budget \$$BUDGET, results in $RES"
RC=0
RESULTS_DIR="$RES" "$KIT/run.sh" "$MODEL" "ader aderc" T9-dead-exports "$BUDGET" "$REPEATS" 7< <(printf '%s\0' ${KIT_SECRETS[@]+"${KIT_SECRETS[@]}"}) || { RC=$?; echo "ab-code: run.sh ended early with exit $RC (see above); the table shows what ran" >&2; }
TSV=$(ls "$RES"/*/results.tsv 2>/dev/null | head -1)
[ -n "$TSV" ] || { echo "ab-code: no results" >&2; exit 1; }
node "$KIT/lib/summarize.mjs" "$TSV"
echo; echo "code.* calls per aderc run (voluntary use):"
# One line per aderc row of results.tsv: a run that made no host call has no audit log and still gets its line.
DIR="$(dirname "$TSV")"
while IFS=$'\t' read -r task mode rep _; do
  [ "$mode" = aderc ] || continue
  f="$DIR/$task.aderc.$rep.audit.jsonl"
  if [ -f "$f" ]; then
    echo "  $task.aderc.$rep: $(grep -c '"function":"code\.' "$f" || true) of $(grep -c . "$f" || true) host calls"
  else
    echo "  $task.aderc.$rep: 0 of 0 host calls (no audit log)"
  fi
done < <(tail -n +2 "$TSV")
exit "$RC"
