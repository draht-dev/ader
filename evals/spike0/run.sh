#!/usr/bin/env bash
# Spike 0 for draht-dev/ops#198: tasks x {std, code} with the existing draht codemode.
#   ./run.sh <model[:thinking]> [modes="std code"] [tasks=all] [budget_usd=3.00] [repeats=1]
#   std   = --tools read,bash,edit,write                                   (4 standard tools)
#   code  = --tools read,bash,edit,write,codemode + codemode.mode "only"   (model sees only codemode; built-ins via tools.*)
#   code0 = --tools codemode                                               (literal variant)
#   codeh = code + --append-system-prompt lib/codemode-hint.txt            ("compute in the script, no Node")
# Codemode itself is allowed via <workdir>/.draht/permissions.yml (see below).
# Uses draht's normal login (agent dir untouched). Mode settings go to <workdir>/.draht/settings.json, trusted with -a.
set -uo pipefail
KIT="$(cd "$(dirname "$0")" && pwd)"; export KIT
DRAHT="${DRAHT:-$KIT/tools/node_modules/.bin/draht}"
MODEL="${1:?model, e.g. anthropic/claude-haiku-5-5:low}"; MODES="${2:-std code}"; TASKS="${3:-all}"; BUDGET="${4:-3.00}"; REPEATS="${5:-1}"
[ -f "$KIT/lib/codemode-hint.txt" ] || { echo "missing lib/codemode-hint.txt" >&2; exit 1; }
[ "$TASKS" = all ] && TASKS="$(ls "$KIT/tasks")"
WORK="${SPIKE_WORK:-${TMPDIR:-/tmp}/ader-spike0}"
OUT="$KIT/results/$(date +%Y%m%d-%H%M%S)-${MODEL//[\/:]/_}"; mkdir -p "$OUT"; TOTAL=0
{ echo "model=$MODEL modes=$MODES repeats=$REPEATS budget=$BUDGET"; echo "draht=$("$DRAHT" --version)"; echo "host=$(uname -srm)"; date -Is; } > "$OUT/meta.txt"
printf 'task\tmode\trep\tpass\twall_s\tturns\tinput\tcache_read\toutput\tcost_usd\ttools\tcodemode_failed\tstop\n' | tee "$OUT/results.tsv"
for rep in $(seq 1 "$REPEATS"); do for t in $TASKS; do for m in $MODES; do
  W="$WORK/$t-$m"; "$KIT/prepare.sh" "$t" "$W" >/dev/null
  mkdir -p "$W/.draht"
  EXTRA=()
  case $m in
    std)   TOOLS=read,bash,edit,write; echo '{}' > "$W/.draht/settings.json";;
    code)  TOOLS=read,bash,edit,write,codemode; echo '{"codemode":{"mode":"only"}}' > "$W/.draht/settings.json";;
    code0) TOOLS=codemode; echo '{"codemode":{"mode":"only"}}' > "$W/.draht/settings.json";;
    codeh) TOOLS=read,bash,edit,write,codemode; echo '{"codemode":{"mode":"only"}}' > "$W/.draht/settings.json"; EXTRA=(--append-system-prompt "$KIT/lib/codemode-hint.txt");;
  esac
  # Headless runs cannot answer approvals. draht asks for codemode itself by default, so allow it;
  # every tool call inside a script still passes the same gate as in std mode.
  case $m in code*) printf "rules:\n  - tool: codemode\n    action: allow\n" > "$W/.draht/permissions.yml";; esac
  ID="$t.$m.$rep"; EV="$OUT/$ID.jsonl"; S=$(date +%s.%N)
  (cd "$W" && timeout 900 "$DRAHT" --no-session --no-mcp --mode json -a --model "$MODEL" --tools "$TOOLS" ${EXTRA[@]+"${EXTRA[@]}"} -p "$(cat "$KIT/tasks/$t/prompt.txt")" > "$EV" 2> "$OUT/$ID.err" < /dev/null)
  WALL=$(node -e "console.log((($(date +%s.%N))-($S)).toFixed(1))")
  (cd "$W" && bash "$KIT/tasks/$t/check.sh" > "$OUT/$ID.check" 2>&1); case $? in 0) P=PASS;; 3) P=SCRATCH;; *) P=FAIL;; esac
  (cd "$W" && git add -A >/dev/null 2>&1; git diff --cached --stat start > "$OUT/$ID.diffstat" 2>&1; git diff --cached --binary start > "$OUT/$ID.diff" 2>/dev/null)
  M=$(node "$KIT/lib/metrics.mjs" "$EV")
  ROW=$(echo "$M" | node -e 'const r=JSON.parse(require("fs").readFileSync(0));console.log([r.turns,r.input,r.cacheRead,r.output,r.costUsd,JSON.stringify(r.toolCalls),r.codemodeFailed,r.stopReason].join("\t"))')
  printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$t" "$m" "$rep" "$P" "$WALL" "$ROW" | tee -a "$OUT/results.tsv"
  TOTAL=$(echo "$M" | node -e "console.log(($TOTAL)+JSON.parse(require('fs').readFileSync(0)).costUsd)")
  node -e "process.exit(($TOTAL)>($BUDGET)?1:0)" || { echo "BUDGET STOP: \$$TOTAL > \$$BUDGET" | tee -a "$OUT/meta.txt"; exit 2; }
done; done; done
echo "total cost \$$TOTAL" | tee -a "$OUT/meta.txt"; echo "results: $OUT/results.tsv"
