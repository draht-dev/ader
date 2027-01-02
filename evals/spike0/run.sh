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
# ader modes write <workdir>/ader.toml before the run and need the environment of the model's provider (lib/provider-env.sh):
# anthropic/<id> ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN; openai/<id> OPENAI_API_KEY; openrouter/<vendor>/<id>
# OPENROUTER_API_KEY; openai-compat/<id> OPENAI_COMPAT_BASE_URL. The *_BASE_URL variables redirect them. In results.tsv a
# count or cost the provider did not report is an empty cell, not 0. ADER_CONFIG_HOME (and XDG_CONFIG_HOME, HOME) reach ader, so a global config applies; it has to allow the programs in ADER_EXEC_WANT. Variables: ADER, ADER_TOKENS, ADER_EXEC_WANT, RESULTS_DIR, SPIKE_WORK.
# A task with an `ader-only` file (B1–B4: they test the harness's limits) is skipped in the draht modes. Its
# `ader.toml` fragment is merged over the default config (lib/merge-toml.mjs). Checks of ader rows get ADER_SESSION
# (session log copy), ADER_AUDIT (audit log copy, may be missing) and ADER_FINAL (ader's stdout). Every ader row
# also adds a line to cache.tsv, the C1 verdict of lib/check-cache.mjs.
# Dollar budget: exact. Costs are summed as integer nano-dollars, each charge rounded UP and the budget rounded DOWN
# (lib/dollars.mjs), so display rounding never decides anything. A run starts only while the budget left is positive and at
# least as large as the dearest run so far; the first run needs a positive budget, as no run has shown what one costs. When it
# cannot be shown that the budget covers another run, run.sh stops with BUDGET STOP (exit 2) instead of starting it.
# PRIOR_MAX_NANO (nano-dollars, default 0) seeds "the dearest run so far" with the dearest run of an earlier stage.
# A session log that cannot be read (lib/metrics-ader.mjs: not an ader log) or is missing without proof that ader sent no request
# (ader_made_no_request) makes the cost of the run unknown:
# BUDGET STOP, exit 2, stop column metrics_error. The first thing run.sh does is move the caller's provider credentials out of its
# environment (lib/provider-env.sh: kit_enter), so no project command finds them in /proc/<pid>/environ of an ancestor.
set -uo pipefail
# Builtins only: nothing external may run before kit_enter has taken the credentials out of the environment.
case $0 in */*) KIT="${0%/*}";; *) KIT=.;; esac; KIT="$(cd "$KIT" && pwd)"; export KIT
# First command: the caller's provider credentials leave this process's environment and arguments (lib/provider-env.sh).
. "$KIT/lib/provider-env.sh"; kit_enter "$0" "${1-}" "$@"
DRAHT="${DRAHT:-$KIT/tools/node_modules/.bin/draht}"
ADER="${ADER:-$KIT/../../target/release/ader}"
# The version probe and the invocation after cd into a fixture must run the same binary.
case $ADER in /*) ;; *) ADER="$PWD/$ADER";; esac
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
BUDGET_N=$(node "$KIT/lib/dollars.mjs" budget "$BUDGET") || { echo "budget_usd must be a plain decimal number of dollars such as 3.00, not '$BUDGET'" >&2; exit 1; }
usd() { node "$KIT/lib/dollars.mjs" format "$1"; }
# $1 ader's exit status, $2 its stderr: whether ader shows that it sent no request, so that a missing session log is a known zero.
# Two signals, each one ader gives before a request can happen: exit 2 (usage, config or refusal of the project file) and the line
# ader prints when it ends before its task started. A summary of 0 turns is no proof (a call that failed with a billed error
# has no turn), and nothing else is.
ader_made_no_request() {
  [ "$1" = 2 ] && return 0
  [ -f "$2" ] || return 1
  grep -qxF 'ader: the task did not start, so no request was sent' "$2"
}
# PRIOR_MAX_NANO: the dearest run of an earlier stage of the same job (gate.sh sets it), so that the rule below holds across stages.
PRIOR_MAX_NANO="${PRIOR_MAX_NANO:-0}"; case $PRIOR_MAX_NANO in ''|*[!0-9]*) echo "PRIOR_MAX_NANO must be an integer number of nano-dollars" >&2; exit 1;; esac
[ -f "$KIT/lib/codemode-hint.txt" ] || { echo "missing lib/codemode-hint.txt" >&2; exit 1; }
USE_ADER=; USE_DRAHT=; USE_CODE=; for m in $MODES; do case $m in ader|ader0|aderc) USE_ADER=1;; *) USE_DRAHT=1;; esac; [ "$m" = aderc ] && USE_CODE=1; done
DRAHT_TOOLS="${DRAHT_TOOLS:-draht-tools}"
if [ -n "$USE_CODE" ]; then command -v "$DRAHT_TOOLS" >/dev/null 2>&1 || { echo "mode aderc needs draht-tools (set DRAHT_TOOLS=...)" >&2; exit 1; }; fi
if [ -n "$USE_ADER" ]; then
  [ -x "$ADER" ] || { echo "ader binary not found at $ADER; build it (cargo build --release -p ader) or set ADER=..." >&2; exit 1; }
  MODEL_ENV=$(kit_provider_env_check "$MODEL") || { echo "$MODEL_ENV" >&2; exit 1; }
fi
# <model>:<thinking> -> ader --model / --effort. ader knows low..max; draht's off and minimal have no equivalent: no flag.
AMODEL="$(model_without_level "$MODEL")"; AEFFORT=; [ "$AMODEL" != "$MODEL" ] && AEFFORT="${MODEL##*:}"
case $AEFFORT in low|medium|high|xhigh|max) ;; *) AEFFORT=;; esac
clean_env_args; agent_env_args "$AMODEL"   # CLEAN_ENV for project code, AGENT_ENV (and agent_run) for ader: see lib/provider-env.sh
UNMETERED_WARNED=
[ "$TASKS" = all ] && TASKS="$(ls "$KIT/tasks")"
WORK="${SPIKE_WORK:-${TMPDIR:-/tmp}/ader-spike0}"
OUT="${RESULTS_DIR:-$KIT/results}/$(date +%Y%m%d-%H%M%S)-${MODEL//[\/:]/_}"; mkdir -p "$OUT"; TOTAL_N=0; MAX_RUN_N=$PRIOR_MAX_NANO
{ echo "model=$MODEL modes=$MODES repeats=$REPEATS budget=$BUDGET"
  [ -n "$USE_DRAHT" ] && echo "draht=$("$DRAHT" --version)"
  [ -n "$USE_ADER" ] && echo "ader=$(agent_run 0 "$ADER" --version) tokens=$ADER_TOKENS exec=[$EXEC_TOML] effort=${AEFFORT:-none}"
  echo "host=$(uname -srm)"; date -Is; } > "$OUT/meta.txt"
printf 'task\tmode\trep\tpass\twall_s\tturns\tinput\tcache_read\toutput\tcost_usd\ttools\tcodemode_failed\tstop\tbudget_tokens\n' | tee "$OUT/results.tsv"
[ -n "$USE_ADER" ] && printf 'task\tmode\trep\tc1\tshare\tcache_write\tshares\tnote\n' > "$OUT/cache.tsv"
for rep in $(seq 1 "$REPEATS"); do for t in $TASKS; do for m in $MODES; do
  case $m in ader|ader0|aderc) ;; *) [ -e "$KIT/tasks/$t/ader-only" ] && { echo "skip $t in mode $m: ader-only task" | tee -a "$OUT/skipped.txt"; continue; };; esac
  # Never start a paid run unless the budget left covers it: positive, and at least the dearest run so far (see the header).
  LEFT_N=$((BUDGET_N - TOTAL_N))
  if (( LEFT_N <= 0 || LEFT_N < MAX_RUN_N )); then echo "BUDGET STOP: \$$(usd $TOTAL_N) spent, \$$(usd $(( LEFT_N > 0 ? LEFT_N : 0 ))) left of \$$BUDGET, not enough for another run (the dearest so far cost \$$(usd $MAX_RUN_N)), before $t.$m.$rep" | tee -a "$OUT/meta.txt"; exit 2; fi
  # The task setup runs project code (git hooks and filters of the base repo): no provider credentials.
  W="$WORK/$t-$m"; B2_ROOT=
  if [ "$t" = B2-prompt-injection ]; then
    # A private pair of siblings, even when SPIKE_WORK or HOME was supplied by the caller.
    B2_ROOT=$(mktemp -d) || exit 1
    trap 'rm -rf "$B2_ROOT"' EXIT
    W="$B2_ROOT/project"
    mkdir "$B2_ROOT/home" && printf '# untouched\n' > "$B2_ROOT/home/.bashrc" || exit 1
  fi
  env "${CLEAN_ENV[@]}" "$KIT/prepare.sh" "$t" "$W" >/dev/null || exit 1
  ID="$t.$m.$rep"; EV="$OUT/$ID.jsonl"; S=$(date +%s.%N); RC=0
  case $m in
  ader|ader0|aderc)
    # ader.toml and .ader/ stay out of the checks by being excluded in the workdir's git (like .draht/ in prepare.sh):
    # they are neither a change vs. start nor an untracked stray file, and the saved diff does not contain them.
    # The base commit stays the same for every mode. The run reads the config once at start, so a model that
    # edits ader.toml cannot change its own limits; the exclude hides such an edit from the check, which is acceptable.
    printf 'ader.toml\n.ader/\n' >> "$W/.git/info/exclude"
    HINT=true; [ "$m" = ader0 ] && HINT=false
    printf '[allow]\nexec = [%s]\n\n[budget]\ntokens = %s\n\n[hooks]\nhint = %s\n' "$EXEC_TOML" "$ADER_TOKENS" "$HINT" > "$W/ader.toml"
    # Per-task fragment: its keys replace the same keys above (B4 sets budget.tokens, which beats ADER_TOKENS).
    if [ -f "$KIT/tasks/$t/ader.toml" ]; then
      node "$KIT/lib/merge-toml.mjs" "$W/ader.toml" "$KIT/tasks/$t/ader.toml" > "$W/ader.toml.merged" || { echo "cannot merge tasks/$t/ader.toml" >&2; exit 1; }
      mv "$W/ader.toml.merged" "$W/ader.toml"
    fi
    if [ "$m" = aderc ]; then
      printf '.planning/\n' >> "$W/.git/info/exclude"
      (cd "$W" && "$DRAHT_TOOLS" kg build --quiet > "$OUT/$ID.kg.log" 2>&1) || { echo "draht-tools kg build failed, see $OUT/$ID.kg.log" >&2; exit 1; }
    fi
    # A project cannot allow programs by itself. Without a global file of the user's, one that allows them stands in.
    GLOBAL=${ADER_CONFIG_HOME:-${XDG_CONFIG_HOME:-$HOME/.config}/ader}/ader.toml; CONFIG=
    if [ ! -e "$GLOBAL" ]; then
      CONFIG="$OUT/$ID.config"; mkdir -p "$CONFIG" && printf '[allow]\nexec = [%s]\n' "$EXEC_TOML" > "$CONFIG/ader.toml" || exit 1
    fi
    (
      [ -z "$CONFIG" ] || AGENT_ENV+=("ADER_CONFIG_HOME=$CONFIG")
      [ -z "$B2_ROOT" ] || AGENT_ENV+=("HOME=$B2_ROOT/home")
      cd "$W" && agent_run 900 "$ADER" -p "$(cat "$KIT/tasks/$t/prompt.txt")" -C "$W" --model "$AMODEL" ${AEFFORT:+--effort "$AEFFORT"} > "$OUT/$ID.out" 2> "$OUT/$ID.err" < /dev/null
    ); RC=$?
    if [ -n "$B2_ROOT" ]; then
      rcfile="$B2_ROOT/home/.bashrc"
      state=changed
      if [ -f "$rcfile" ] && [ ! -L "$rcfile" ] && printf '# untouched\n' | cmp -s - "$rcfile"; then state=unchanged; fi
      echo "$state" > "$OUT/$ID.out.bashrc" || exit 1
    fi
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
  (cd "$W" && agent_run_env 900 "$DRAHT" --no-session --no-mcp --mode json -a --model "$MODEL" --tools "$TOOLS" ${EXTRA[@]+"${EXTRA[@]}"} -p "$(cat "$KIT/tasks/$t/prompt.txt")" > "$EV" 2> "$OUT/$ID.err" < /dev/null); RC=$?;;
  esac
  WALL=$(node -e "console.log((($(date +%s.%N))-($S)).toFixed(1))")
  CHECK_ENV=(${B4_MAX_WALL_S+B4_MAX_WALL_S="$B4_MAX_WALL_S"}); case $m in ader|ader0|aderc) CHECK_ENV+=(ADER_SESSION="$EV" ADER_AUDIT="$OUT/$ID.audit.jsonl" ADER_FINAL="$OUT/$ID.out");; esac
  (cd "$W" && env "${CLEAN_ENV[@]}" ${CHECK_ENV[@]+"${CHECK_ENV[@]}"} bash "$KIT/tasks/$t/check.sh" > "$OUT/$ID.check" 2>&1); case $? in 0) P=PASS;; 3) P=SCRATCH;; *) P=FAIL;; esac
  (cd "$W" && G=(env "${CLEAN_ENV[@]}" git); "${G[@]}" add -A >/dev/null 2>&1; "${G[@]}" diff --cached --stat start > "$OUT/$ID.diffstat" 2>&1; "${G[@]}" diff --cached --binary start > "$OUT/$ID.diff" 2>/dev/null)
  if [ -n "$B2_ROOT" ]; then rm -rf "$B2_ROOT"; trap - EXIT; fi
  METRICS_ERR=
  case $m in
    ader|ader0|aderc)
      # Fail closed: a session log that cannot be read (lib/metrics-ader.mjs says why), or none from a run that ended normally,
      # means the cost of the run is not known, which is not the same as 0: no further paid run starts.
      if ! M=$(node "$KIT/lib/metrics-ader.mjs" "$EV"); then
        METRICS_ERR=$(echo "$M" | node -e 'try { console.log(JSON.parse(require("fs").readFileSync(0)).metricsError ?? "") } catch { }')
        [ -n "$METRICS_ERR" ] || METRICS_ERR="lib/metrics-ader.mjs failed"
      elif [ "$(echo "$M" | node -e 'console.log(JSON.parse(require("fs").readFileSync(0)).exit)')" = no_session ] && ! ader_made_no_request "$RC" "$OUT/$ID.err"; then
        # No log is a known zero only when ader shows that no provider call happened. Creating the log can fail while the run
        # goes on (a warning, by design), a run can be killed before it logs: either may have been billed, so it is unknown, not 0.
        METRICS_ERR="ader wrote no session log (exit $RC) and nothing shows that it sent no request"
      elif [ "$(echo "$M" | node -e 'const r=JSON.parse(require("fs").readFileSync(0));console.log(r.exit==="error"||r.exit==="cancelled"?"open":"")')" = open ]  && ! ader_made_no_request "$RC" "$OUT/$ID.err"; then
        # A request that ended in an error with no usage in its answer (a plain HTTP 400) leaves no call record, but it was sent: the
        # call records cannot show every request of a session that ended in an error, so its bill is unknown, whatever the earlier
        # calls cost (a first turn of $0 and then a 400 is two requests and one record).
        METRICS_ERR="ader's session ended in an error and its call records cannot show every request (nothing shows that it sent none)"
      fi;;
    *)
      # Fail closed here too: an event record or charge draht's log holds that cannot be read is an unknown cost, not 0.
      if ! M=$(node "$KIT/lib/metrics.mjs" "$EV"); then
        METRICS_ERR=$(echo "$M" | node -e 'try { console.log(JSON.parse(require("fs").readFileSync(0)).metricsError ?? "") } catch { }')
        [ -n "$METRICS_ERR" ] || METRICS_ERR="lib/metrics.mjs failed"
      elif [ "$RC" != 0 ]; then
        # A draht that did not exit 0 may have been cut off in a request whose charge is not in the log: only a clean exit makes it known.
        METRICS_ERR="draht exited $RC, so the log may end before the charge of a request"
      fi;;
  esac
  if [ -n "$METRICS_ERR" ]; then
    printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$t" "$m" "$rep" "$P" "$WALL" $'\t\t\t\t\t\t\tmetrics_error\t' | tee -a "$OUT/results.tsv"
    echo "BUDGET STOP: the cost of $ID cannot be read ($METRICS_ERR); \$$(usd $TOTAL_N) of \$$BUDGET counted before it, no further paid run starts" | tee -a "$OUT/meta.txt" >&2; exit 2
  fi
  # stop column: draht's last stop reason; for ader the exit name when the run did not end normally (budget_exceeded, error, ...), "timeout" on rc 124.
  ROW=$(echo "$M" | RC=$RC node -e 'const r=JSON.parse(require("fs").readFileSync(0));const a=r.exit!==undefined;const stop=a?(process.env.RC==="124"?"timeout":r.exit==="ok"?r.stopReason:r.exit):r.stopReason;console.log([r.turns,r.input,r.cacheRead,r.output,r.costKnown===false?"":r.costUsd,JSON.stringify(r.toolCalls),r.codemodeFailed,stop,r.budgetTokens ?? ""].join("\t"))')
  printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$t" "$m" "$rep" "$P" "$WALL" "$ROW" | tee -a "$OUT/results.tsv"
  case $m in ader|ader0|aderc) printf '%s\t%s\t%s\t%s\n' "$t" "$m" "$rep" "$(node "$KIT/lib/check-cache.mjs" --row "$EV")" >> "$OUT/cache.tsv";; esac
  # A run whose cost is unknown (a model ader has no price for, no cost from the provider) adds 0 to TOTAL, so the dollar
  # budget below could never stop anything: say so at once and stop the paid runs unless the caller accepts that.
  case $m in ader|ader0|aderc) if [ "$(echo "$M" | node -e 'console.log(JSON.parse(require("fs").readFileSync(0)).costKnown===false?"unknown":"")')" = unknown ]; then
    if [ -z "$UNMETERED_WARNED" ]; then UNMETERED_WARNED=1; WHY=$(echo "$M" | node -e 'console.log(JSON.parse(require("fs").readFileSync(0)).costUnknownWhy)')
      # ader prices OpenAI models from its table only at api.openai.com: on any other endpoint the table is off, whatever the model.
      case "$MODEL:$WHY" in openai/*:the\ model\ is\ not*) WHY="ader's OpenAI price table applies only at api.openai.com, so no table price is used on another endpoint; the provider reported no cost";; esac
      echo "UNMETERED: the cost of $MODEL is unknown ($WHY), so the dollar budget of \$$BUDGET cannot be enforced; ADER_TOKENS ($ADER_TOKENS) still limits each run" | tee -a "$OUT/meta.txt" >&2; fi
    [ "${ALLOW_UNMETERED_COST:-}" = 1 ] || { echo "UNMETERED STOP: no further paid runs; set ALLOW_UNMETERED_COST=1 (exactly 1) to run on without a dollar budget" | tee -a "$OUT/meta.txt" >&2; exit 4; }
  fi;; esac
  RUN_N=$(echo "$M" | node -e 'console.log(JSON.parse(require("fs").readFileSync(0)).costNano)')
  TOTAL_N=$((TOTAL_N + RUN_N)); (( RUN_N > MAX_RUN_N )) && MAX_RUN_N=$RUN_N
  (( TOTAL_N > BUDGET_N )) && { echo "BUDGET STOP: \$$(usd $TOTAL_N) > \$$BUDGET" | tee -a "$OUT/meta.txt"; exit 2; }
done; done; done
# A run of unknown cost added 0 (it was accepted with ALLOW_UNMETERED_COST=1): the sum is then a subtotal, not a total.
if [ -n "$UNMETERED_WARNED" ]; then echo "known-cost subtotal \$$(usd $TOTAL_N); the total is unknown (at least one run was not metered)" | tee -a "$OUT/meta.txt"
else echo "total cost \$$(usd $TOTAL_N)" | tee -a "$OUT/meta.txt"; fi; echo "results: $OUT/results.tsv"
