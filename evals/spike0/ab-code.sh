#!/usr/bin/env bash
# The live A/B of draht-dev/ader#22 in one command: T9 (unused exports) with and without tools.code.*.
#   ./ab-code.sh <model[:level]> [repeats=3] [budget_usd=6.00]
#   modes ader (no code.*) and aderc (code.* over a graph that draht-tools builds in the workdir), <repeats> runs each.
# Prints the per-mode table (pass, turns, tokens, cost) and, per aderc run, how many code.* calls the model made on
# its own (the audit log's `function` entries; the prompt does not mention code.* beyond the declarations).
# Needs ANTHROPIC_API_KEY (or ANTHROPIC_AUTH_TOKEN), the ader binary (see run.sh) and draht-tools.
set -uo pipefail
KIT="$(cd "$(dirname "$0")" && pwd)"; export KIT
MODEL="${1:?model, e.g. anthropic/claude-haiku-5-5:low}"; REPEATS="${2:-3}"; BUDGET="${3:-6.00}"
case $REPEATS in ''|*[!0-9]*|0) echo "repeats must be a positive integer" >&2; exit 2;; esac
RES="$(mktemp -d "${TMPDIR:-/tmp}/ader-code-ab.XXXXXX")"
echo "ab-code: $MODEL, $REPEATS repeat(s) x 2 modes on T9, budget \$$BUDGET, results in $RES"
RESULTS_DIR="$RES" "$KIT/run.sh" "$MODEL" "ader aderc" T9-dead-exports "$BUDGET" "$REPEATS" || echo "ab-code: run.sh ended early (see above); the table shows what ran" >&2
TSV=$(ls "$RES"/*/results.tsv 2>/dev/null | head -1)
[ -n "$TSV" ] || { echo "ab-code: no results" >&2; exit 1; }
node "$KIT/lib/summarize.mjs" "$TSV"
echo; echo "code.* calls per aderc run (voluntary use):"
for f in "$(dirname "$TSV")"/T9-dead-exports.aderc.*.audit.jsonl; do
  [ -f "$f" ] || { echo "  none: no audit log (no host call was made)"; break; }
  echo "  $(basename "$f" .audit.jsonl): $(grep -c '"function":"code\.' "$f") of $(grep -c . "$f") host calls"
done
