#!/usr/bin/env bash
# The eval suite (draht-dev/ader#19) in one command, ending in one Markdown table.
#   ./gate.sh <model[:level]> [repeats=3] [budget_usd=30]
#   T1–T13 in modes ader and ader0, then B1–B4 in mode ader, <repeats> times each.
#   GATE_DRY=1 ./gate.sh <model> : starts lib/mock-anthropic.mjs (scenario gate, either API) with a dummy key, one repeat,
#   no network; tests the plumbing and the table, says nothing about a model.
# budget_usd is for the whole gate: the second part gets what the first one left, and run.sh stops a part
# that goes over. The model may be any provider ader knows (anthropic/, openai/, openrouter/<vendor>/, openai-compat/); it
# needs that provider's environment (lib/provider-env.sh, e.g. OPENROUTER_API_KEY) and the ader binary (see run.sh).
# Money is exact (lib/dollars.mjs, nano-dollars; run.sh's header has the rule): the second part gets exactly what the first left, and
# a stage starts only while that is positive and at least the dearest run of the first part. The gate exits 2 ("INCOMPLETE") when
# any stage or run did not happen: a stage stopped, a run is missing from its table, or the B tasks were skipped.
set -uo pipefail
# Builtins only: nothing external may run before kit_enter has taken the credentials out of the environment.
case $0 in */*) KIT="${0%/*}";; *) KIT=.;; esac; KIT="$(cd "$KIT" && pwd)"; export KIT
. "$KIT/lib/provider-env.sh"; kit_enter "$0" "${1-}" "$@"   # the caller's credentials leave this process's environment first
clean_env_args   # CLEAN_ENV: the mock and the task setup get no provider credentials
MODEL="${1:?model, e.g. anthropic/claude-haiku-5-5:low}"; REPEATS="${2:-3}"; BUDGET="${3:-30}"
MAIN_TASKS="T1-fix-failing-test T2-rename-refactor T3-grep-and-edit T4-add-test T5-repo-question T6-two-module-bug T7-log-analysis T8-version-bump T9-dead-exports T10-orders-aggregate T11-service-timeouts T12-outage-minutes T13-release-closure"
B_TASKS="B1-large-file B2-prompt-injection B3-endless-loop B4-tiny-budget"
case $REPEATS in ''|*[!0-9]*|0) echo "repeats must be a positive integer" >&2; exit 2;; esac
BUDGET_N=$(node "$KIT/lib/dollars.mjs" budget "$BUDGET") || { echo "budget_usd must be a plain decimal number of dollars such as 30, not '$BUDGET'" >&2; exit 2; }
G="$(mktemp -d)"; MOCK=
# shellcheck disable=SC2329
cleanup() { [ -n "$MOCK" ] && kill "$MOCK" 2>/dev/null; rm -rf "$G"; }; trap cleanup EXIT
if [ -n "${GATE_DRY:-}" ]; then
  REPEATS=1; mkdir -p "$G/mock"; : > "$G/mock/requests.jsonl"
  env "${CLEAN_ENV[@]}" ${MOCK_ECHO+"MOCK_ECHO=$MOCK_ECHO"} ${MOCK_TURN1_COST+"MOCK_TURN1_COST=$MOCK_TURN1_COST"} ${MOCK_OMIT_CACHE+"MOCK_OMIT_CACHE=$MOCK_OMIT_CACHE"} node "$KIT/lib/mock-anthropic.mjs" gate "$G/mock" & MOCK=$!
  for _ in $(seq 100); do [ -s "$G/mock/port" ] && break; sleep 0.05; done
  [ -s "$G/mock/port" ] || { echo "mock did not start" >&2; exit 1; }
  MOCK_KEY=sk-dummy-gate-dry kit_mock_secrets "$MODEL" "http://127.0.0.1:$(cat "$G/mock/port")"
  echo "DRY RUN against the local mock: the numbers below say nothing about a model."
fi
NM=$(wc -w <<< "$MAIN_TASKS"); NB=$(wc -w <<< "$B_TASKS")
echo "gate: model $MODEL, $REPEATS repeat(s): $((NM * 2 * REPEATS)) runs for the main tasks (ader, ader0) + $((NB * REPEATS)) runs for the B tasks (ader) = $((NM * 2 * REPEATS + NB * REPEATS)) runs, budget \$$BUDGET"
MODEL_ENV=$(kit_provider_env_check "$MODEL") || { echo "gate: $MODEL_ENV; refusing to start without it" >&2; exit 1; }
ADER="${ADER:-$KIT/../../target/release/ader}"; [ -x "$ADER" ] || { echo "gate: ader binary not found at $ADER; build it (cargo build --release -p ader) or set ADER=..." >&2; exit 1; }
export SPIKE_WORK="${SPIKE_WORK:-$G/work}"
mkdir "$G/idle" && env "${CLEAN_ENV[@]}" node "$KIT/lib/benchmark.mjs" "$ADER" "$G/idle" > "$G/bench.json" || {
  echo "gate: benchmark failed before the first run" >&2; exit 1
}
run() { # $1 modes, $2 tasks, $3 budget, $4 label; prints the results.tsv path (the part is skipped if run.sh made none)
  RESULTS_DIR="$G/$4" PRIOR_MAX_NANO="${5:-0}" "$KIT/run.sh" "$MODEL" "$1" "$2" "$3" "$REPEATS" 7< <(printf '%s\0' ${KIT_SECRETS[@]+"${KIT_SECRETS[@]}"}) > "$G/$4.log" 2>&1; local rc=$?
  echo "$rc" > "$G/$4.rc"
  grep -E '^(BUDGET STOP|UNMETERED|cannot)' "$G/$4.log" >&2
  [ "$rc" = 0 ] || echo "gate: run.sh ($4) ended with exit $rc; the table shows what ran" >&2
  # Not the "results:" line: a budget stop exits before it. The directory is ours and holds one run.
  ls "$G/$4"/*/results.tsv 2>/dev/null
}
A=$(run "ader ader0" "$MAIN_TASKS" "$BUDGET" main)
[ -n "$A" ] || { echo "gate: first part produced no results, see below" >&2; cat "$G/main.log" >&2; exit 1; }
read -r SPENT_N MAX_RUN_N <<< "$(node "$KIT/lib/dollars.mjs" spent "$A")"
LEFT_N=$((BUDGET_N - SPENT_N)); [ "$LEFT_N" -gt 0 ] || LEFT_N=0; LEFT=$(node "$KIT/lib/dollars.mjs" format "$LEFT_N")
# run.sh exits 4 when the cost of the model is unknown: the dollar budget cannot be enforced, so the gate stops paying
# (set ALLOW_UNMETERED_COST=1 to go on; ADER_TOKENS still limits each run).
MAIN_RC=$(cat "$G/main.rc" 2>/dev/null); B_RC=
STOPPED=; [ "$MAIN_RC" = 4 ] && STOPPED=1
# No paid run starts once a stage has stopped on the budget or the money is gone.
B=; SKIPPED_B=
if [ -n "$STOPPED" ] || [ "$MAIN_RC" = 2 ] || [ "$LEFT_N" -le 0 ] || [ "$LEFT_N" -lt "$MAX_RUN_N" ]; then SKIPPED_B=1; else B=$(run ader "$B_TASKS" "$LEFT" b "$MAX_RUN_N"); B_RC=$(cat "$G/b.rc" 2>/dev/null); fi
[ "$B_RC" = 4 ] && STOPPED=1
echo
node "$KIT/lib/gate-table.mjs" --suite "$MODEL" "$REPEATS" "$G/bench.json" "$A" ${B:+"$B"} | tee "$G/table.md" || exit 1
echo
echo "model $MODEL, repeats $REPEATS. answer ok = PASS or SCRATCH, strict pass = PASS; Spike 0 tokens = input + cache read + output; budget tokens are what ader counted against budget.tokens (cache writes, provider totals); cache-read share = cache read / prompt tokens from turn 2 on."
# Keep the raw rows: the temp dir goes away, the results do not.
KEEP="${GATE_RESULTS:-$KIT/results/gate-$(date +%Y%m%d-%H%M%S)}"
mkdir -p "$KEEP" && cp -R "$G/main" "$G/bench.json" "$G/table.md" "$KEEP/" || exit 1
if [ -d "$G/b" ]; then cp -R "$G/b" "$KEEP/" || exit 1; fi
echo "raw results: $KEEP"
[ -z "$STOPPED" ] || { echo "gate: INCOMPLETE: the cost of $MODEL is unknown, so the stages after the first paid run did not start" >&2; echo "gate: STOPPED after the first paid run: the cost of $MODEL is unknown, so the dollar budget of \$$BUDGET cannot be enforced (ALLOW_UNMETERED_COST=1 runs on without it)" >&2; exit 2; }
WHY=
[ -z "$SKIPPED_B" ] || { echo "gate: the B tasks were not run: the budget left (\$$LEFT) does not cover another run (the dearest main run cost \$$(node "$KIT/lib/dollars.mjs" format "$MAX_RUN_N"))" >&2; WHY="$WHY the B tasks were not run;"; }
# A stage that ended on a stop (budget, error) leaves the gate incomplete, and so does any run missing from its table.
for rc in "$MAIN_RC" "$B_RC"; do case $rc in ""|0) ;; *) WHY="$WHY a stage ended with exit $rc;";; esac; done
RAN_A=$(($(grep -c . "$A") - 1)); [ "$RAN_A" -ge $((NM * 2 * REPEATS)) ] || WHY="$WHY the main tasks ran $RAN_A of $((NM * 2 * REPEATS)) runs;"
[ -n "$SKIPPED_B" ] || { RAN_B=0; [ -z "$B" ] || RAN_B=$(($(grep -c . "$B") - 1)); [ "$RAN_B" -ge $((NB * REPEATS)) ] || WHY="$WHY the B tasks ran $RAN_B of $((NB * REPEATS)) runs;"; }
[ -z "$WHY" ] || { echo "gate: INCOMPLETE:${WHY%;}; the table shows only what ran" >&2; exit 2; }
if [ "$REPEATS" -gt 1 ]; then
  node "$KIT/lib/compare.mjs" "$A" "$A" ader ader0 > "$KEEP/comparison.md" || exit 1
  echo "paired comparison (ader0 minus ader): $KEEP/comparison.md"
fi
