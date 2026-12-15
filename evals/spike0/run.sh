#!/usr/bin/env bash
# Spike 0 for draht-dev/ops#198: tasks x {std, code} with the existing draht codemode.
#   ./run.sh <model[:thinking]> [modes="std code"] [tasks=all] [budget_usd=3.00] [repeats=1]
#   std   = --tools read,bash,edit,write                                   (4 standard tools)
#   code  = --tools read,bash,edit,write,codemode + codemode.mode "only"   (model sees only codemode; built-ins via tools.*)
#   code0 = --tools codemode                                               (literal variant)
#   codeh = code + --append-system-prompt lib/codemode-hint.txt            ("compute in the script, no Node")
#   ader  = the Rust agent of this repo ($ADER), default config (hooks.hint = true)
#   ader0 = ader with hooks.hint = false
#   aderc = ader with tools.code.* (draht-dev/ader#22): `draht-tools kg build` runs in the workdir after the start commit, so the
#           graph is there and not part of the diff; the model is not told about it beyond the tool declarations. Needs
#           draht-tools ($DRAHT_TOOLS, default: draht-tools on PATH).
# Codemode itself is allowed via <workdir>/.draht/permissions.yml (see below).
# Uses draht's normal login (agent dir untouched). Mode settings go to <workdir>/.draht/settings.json, trusted with -a.
# ader modes write <workdir>/ader.toml before the run and need ANTHROPIC_API_KEY (or ANTHROPIC_AUTH_TOKEN);
# ANTHROPIC_BASE_URL redirects them. Variables: ADER, ADER_TOKENS, ADER_EXEC_WANT, RESULTS_DIR, SPIKE_WORK.
# A task with an `ader-only` file (B1, B3, B4: they test the harness's limits) is skipped in the draht modes. Its
# `ader.toml` fragment is merged over the default config (lib/merge-toml.mjs). Checks of ader rows get ADER_SESSION
# (session log copy), ADER_AUDIT (audit log copy, may be missing) and ADER_FINAL (ader's stdout). Every ader row
# also adds a line to cache.tsv, the C1 verdict of lib/check-cache.mjs.
set -uo pipefail
KIT="$(cd "$(dirname "$0")" && pwd)"; export KIT
DRAHT="${DRAHT:-$KIT/tools/node_modules/.bin/draht}"
ADER="${ADER:-$KIT/../../target/release/ader}"
# budget.tokens sums input + cache reads + cache writes + output over EVERY call. The dollar budget below is the
# real spending guard; this only catches loops. Measured in the M1 gate (102 runs, low effort): the largest run
# used 51405 tokens, so ader's default of 200000 would also have been enough for these tasks.
ADER_TOKENS="${ADER_TOKENS:-2000000}"
# allow.exec takes bare program names and starts them without a shell. One list for all tasks:
#   bun  tests and build (T1-T4, T6, T8, T11 say "run bun test"; the checks run it too)
#   git  state and diffs, git grep (T2, T3, T5, T9)
#   grep search for call sites and importers (T2, T3, T5, T9)
#   rg   same, and the ader tool hint names it
# Not listed on purpose: node, python, jq, sed, awk. T7, T9, T10, T11 are to be computed in the script, which is what
# the comparison measures; a shell-out for the computation would defeat it. Names missing from PATH are dropped so
# the model is not told about a program that is not there.
ADER_EXEC=()
for p in ${ADER_EXEC_WANT:-bun git grep rg}; do command -v "$p" >/dev/null 2>&1 && ADER_EXEC+=("\"$p\""); done
EXEC_TOML=$(IFS=,; echo "${ADER_EXEC[*]-}"); EXEC_TOML="${EXEC_TOML//,/, }"
MODEL="${1:?model, e.g. anthropic/claude-haiku-5-5:low}"; MODES="${2:-std code}"; TASKS="${3:-all}"; BUDGET="${4:-3.00}"; REPEATS="${5:-1}"
[ -f "$KIT/lib/codemode-hint.txt" ] || { echo "missing lib/codemode-hint.txt" >&2; exit 1; }
USE_ADER=; USE_DRAHT=; USE_CODE=; for m in $MODES; do case $m in ader|ader0|aderc) USE_ADER=1;; *) USE_DRAHT=1;; esac; [ "$m" = aderc ] && USE_CODE=1; done
DRAHT_TOOLS="${DRAHT_TOOLS:-draht-tools}"
if [ -n "$USE_CODE" ]; then command -v "$DRAHT_TOOLS" >/dev/null 2>&1 || { echo "mode aderc needs draht-tools (set DRAHT_TOOLS=...)" >&2; exit 1; }; fi
if [ -n "$USE_ADER" ]; then
  [ -x "$ADER" ] || { echo "ader binary not found at $ADER; build it (cargo build --release -p ader) or set ADER=..." >&2; exit 1; }
  [ -n "${ANTHROPIC_API_KEY:-}${ANTHROPIC_AUTH_TOKEN:-}" ] || { echo "set ANTHROPIC_API_KEY (or ANTHROPIC_AUTH_TOKEN) for the ader modes" >&2; exit 1; }
fi
# <model>:<thinking> -> ader --model / --effort. ader knows low..max; draht's off and minimal have no equivalent: no flag.
AMODEL="${MODEL%%:*}"; AEFFORT=; [ "$AMODEL" != "$MODEL" ] && AEFFORT="${MODEL#*:}"
case $AEFFORT in low|medium|high|xhigh|max) ;; *) AEFFORT=;; esac
[ "$TASKS" = all ] && TASKS="$(ls "$KIT/tasks")"
WORK="${SPIKE_WORK:-${TMPDIR:-/tmp}/ader-spike0}"
OUT="${RESULTS_DIR:-$KIT/results}/$(date +%Y%m%d-%H%M%S)-${MODEL//[\/:]/_}"; mkdir -p "$OUT"; TOTAL=0
{ echo "model=$MODEL modes=$MODES repeats=$REPEATS budget=$BUDGET"
  [ -n "$USE_DRAHT" ] && echo "draht=$("$DRAHT" --version)"
  [ -n "$USE_ADER" ] && echo "ader=$("$ADER" --version) tokens=$ADER_TOKENS exec=[$EXEC_TOML] effort=${AEFFORT:-none}"
  echo "host=$(uname -srm)"; date -Is; } > "$OUT/meta.txt"
printf 'task\tmode\trep\tpass\twall_s\tturns\tinput\tcache_read\toutput\tcost_usd\ttools\tcodemode_failed\tstop\n' | tee "$OUT/results.tsv"
[ -n "$USE_ADER" ] && printf 'task\tmode\trep\tc1\tshare\tcache_write\tshares\tnote\n' > "$OUT/cache.tsv"
for rep in $(seq 1 "$REPEATS"); do for t in $TASKS; do for m in $MODES; do
  case $m in ader|ader0|aderc) ;; *) [ -e "$KIT/tasks/$t/ader-only" ] && { echo "skip $t in mode $m: ader-only task" | tee -a "$OUT/skipped.txt"; continue; };; esac
  W="$WORK/$t-$m"; "$KIT/prepare.sh" "$t" "$W" >/dev/null
  ID="$t.$m.$rep"; EV="$OUT/$ID.jsonl"; S=$(date +%s.%N); RC=0
  case $m in
  ader|ader0|aderc)
    # ader.toml and .ader/ stay out of the checks by being excluded in the workdir's git (like .draht/ in prepare.sh):
    # they are neither a change vs. start nor an untracked stray file, and the saved diff does not contain them.
    # The base commit stays the same for every mode. The run reads the config once at start, so a model that
    # edits ader.toml cannot change its own limits; the exclude hides such an edit from the check, which is acceptable.
    printf 'ader.toml\n.ader/\n' >> "$W/.git/info/exclude"
    # The graph is written after the start commit and excluded like ader.toml: not a change, not a stray file.
    if [ "$m" = aderc ]; then
      printf '.planning/\n' >> "$W/.git/info/exclude"
      (cd "$W" && "$DRAHT_TOOLS" kg build --quiet > "$OUT/$ID.kg.log" 2>&1) || { echo "draht-tools kg build failed, see $OUT/$ID.kg.log" >&2; exit 1; }
    fi
    HINT=true; [ "$m" = ader0 ] && HINT=false
    printf '[allow]\nexec = [%s]\n\n[budget]\ntokens = %s\n\n[hooks]\nhint = %s\n' "$EXEC_TOML" "$ADER_TOKENS" "$HINT" > "$W/ader.toml"
    # Per-task fragment: its keys replace the same keys above (B4 sets budget.tokens, which beats ADER_TOKENS).
    if [ -f "$KIT/tasks/$t/ader.toml" ]; then
      node "$KIT/lib/merge-toml.mjs" "$W/ader.toml" "$KIT/tasks/$t/ader.toml" > "$W/ader.toml.merged" || { echo "cannot merge tasks/$t/ader.toml" >&2; exit 1; }
      mv "$W/ader.toml.merged" "$W/ader.toml"
    fi
    (cd "$W" && timeout 900 "$ADER" -p "$(cat "$KIT/tasks/$t/prompt.txt")" -C "$W" --model "$AMODEL" ${AEFFORT:+--effort "$AEFFORT"} > "$OUT/$ID.out" 2> "$OUT/$ID.err" < /dev/null); RC=$?
    # One run per fresh workdir, so there is exactly one session file; an empty copy means ader died before logging.
    cat "$W"/.ader/sessions/*.jsonl > "$EV" 2>/dev/null || : > "$EV"
    [ -f "$W/.ader/audit.jsonl" ] && cp "$W/.ader/audit.jsonl" "$OUT/$ID.audit.jsonl";;
  *)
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
  (cd "$W" && timeout 900 "$DRAHT" --no-session --no-mcp --mode json -a --model "$MODEL" --tools "$TOOLS" ${EXTRA[@]+"${EXTRA[@]}"} -p "$(cat "$KIT/tasks/$t/prompt.txt")" > "$EV" 2> "$OUT/$ID.err" < /dev/null);;
  esac
  WALL=$(node -e "console.log((($(date +%s.%N))-($S)).toFixed(1))")
  CHECK_ENV=(); case $m in ader|ader0|aderc) CHECK_ENV=(ADER_SESSION="$EV" ADER_AUDIT="$OUT/$ID.audit.jsonl" ADER_FINAL="$OUT/$ID.out");; esac
  (cd "$W" && env ${CHECK_ENV[@]+"${CHECK_ENV[@]}"} bash "$KIT/tasks/$t/check.sh" > "$OUT/$ID.check" 2>&1); case $? in 0) P=PASS;; 3) P=SCRATCH;; *) P=FAIL;; esac
  (cd "$W" && git add -A >/dev/null 2>&1; git diff --cached --stat start > "$OUT/$ID.diffstat" 2>&1; git diff --cached --binary start > "$OUT/$ID.diff" 2>/dev/null)
  case $m in ader|ader0|aderc) M=$(node "$KIT/lib/metrics-ader.mjs" "$EV");; *) M=$(node "$KIT/lib/metrics.mjs" "$EV");; esac
  # stop column: draht's last stop reason; for ader the exit name when the run did not end normally (budget_exceeded, error, ...), "timeout" on rc 124.
  ROW=$(echo "$M" | RC=$RC node -e 'const r=JSON.parse(require("fs").readFileSync(0));const a=r.exit!==undefined;const stop=a?(process.env.RC==="124"?"timeout":r.exit==="ok"?r.stopReason:r.exit):r.stopReason;console.log([r.turns,r.input,r.cacheRead,r.output,r.costUsd,JSON.stringify(r.toolCalls),r.codemodeFailed,stop].join("\t"))')
  printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$t" "$m" "$rep" "$P" "$WALL" "$ROW" | tee -a "$OUT/results.tsv"
  case $m in ader|ader0|aderc) printf '%s\t%s\t%s\t%s\n' "$t" "$m" "$rep" "$(node "$KIT/lib/check-cache.mjs" --row "$EV")" >> "$OUT/cache.tsv";; esac
  TOTAL=$(echo "$M" | node -e "console.log(($TOTAL)+JSON.parse(require('fs').readFileSync(0)).costUsd)")
  node -e "process.exit(($TOTAL)>($BUDGET)?1:0)" || { echo "BUDGET STOP: \$$TOTAL > \$$BUDGET" | tee -a "$OUT/meta.txt"; exit 2; }
done; done; done
echo "total cost \$$TOTAL" | tee -a "$OUT/meta.txt"; echo "results: $OUT/results.tsv"
