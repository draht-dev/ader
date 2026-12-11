#!/usr/bin/env bash
# Plumbing test for the ader modes, no model and no network: run.sh drives the real ader binary against a local mock
# of the Messages API (lib/mock-anthropic.mjs). Proves that run.sh, ader.toml, the session copy, lib/metrics-ader.mjs
# and the results row fit together. Says nothing about how a model behaves.
#   ADER=<binary> ./selftest-ader.sh      (default binary: <repo>/target/release/ader)
set -uo pipefail
KIT="$(cd "$(dirname "$0")" && pwd)"; export KIT
export ADER="${ADER:-$KIT/../../target/release/ader}"
TASK=T1-fix-failing-test; bad=0
T="$(mktemp -d)"; MOCK=
# shellcheck disable=SC2329
cleanup() { [ -n "$MOCK" ] && kill "$MOCK" 2>/dev/null; rm -rf "$T"; }; trap cleanup EXIT
[ -x "$ADER" ] || { echo "ader binary not found at $ADER" >&2; exit 1; }
check() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "BAD  $1: have '$2', want '$3'"; bad=1; fi; }

# $1 scenario. Sets ROW (tab-separated results.tsv data row) and R (results dir).
scenario() {
  local d="$T/$1"; mkdir -p "$d"; : > "$d/requests.jsonl"
  node "$KIT/lib/mock-anthropic.mjs" "$1" "$d" & MOCK=$!
  for _ in $(seq 100); do [ -s "$d/port" ] && break; sleep 0.05; done
  [ -s "$d/port" ] || { echo "BAD  mock did not start" >&2; exit 1; }
  # A dummy key and the mock's URL: nothing can reach a real API.
  ANTHROPIC_API_KEY=sk-dummy-selftest ANTHROPIC_BASE_URL="http://127.0.0.1:$(cat "$d/port")" \
    SPIKE_WORK="$T/work" RESULTS_DIR="$d/results" "$KIT/run.sh" anthropic/claude-haiku-5-5:low "${2:-ader}" "$TASK" 1.00 1 > "$d/run.log" 2>&1
  check "$1: run.sh exit" "$?" 0
  kill "$MOCK" 2>/dev/null; wait "$MOCK" 2>/dev/null; MOCK=
  R=$(echo "$d"/results/*/); ROW=$(sed -n 2p "$R/results.tsv")
}
col() { echo "$ROW" | cut -f"$1"; }

scenario solve ader
check "solve: row"        "$(col 1,2,4,6,7,8,9,10 | tr '\t' ' ')" "$TASK ader PASS 2 1200 2000 50 0.000215"
check "solve: tools"      "$(col 11)" '{"codemode":1}'
check "solve: failed"     "$(col 12)" 0
check "solve: stop"       "$(col 13)" end_turn
for f in jsonl out err check diff; do [ -s "$R/$TASK.ader.1.$f" ] || { echo "BAD  solve: $f copy missing or empty"; bad=1; }; done
check "solve: session type" "$(sed -n 1p "$R/$TASK.ader.1.jsonl" | node -pe 'JSON.parse(require("fs").readFileSync(0)).type')" session
check "solve: stdout"     "$(cat "$R/$TASK.ader.1.out")" "Done."
check "solve: ader.toml/.ader not in diff" "$(grep -c 'ader' "$R/$TASK.ader.1.diffstat" || true)" 0
# What the mock saw: key and endpoint reached it, hint on, exec list and effort from run.sh, tool result came back.
# shellcheck disable=SC2016
check "solve: requests" "$(node -e '
const q=require("fs").readFileSync(process.argv[1],"utf8").trim().split("\n").map(JSON.parse);
const b=q[1]?.body, r=q[0].body;
console.log([q.length, q[0].headers["x-api-key"], r.model, r.tools[0].name, r.tools[0].description.includes("How to use it well"),
  /programs exec may start: [a-z, ]*bun/.test(JSON.stringify(r.system)), r.output_config?.effort ?? r.thinking?.effort ?? "?",
  JSON.stringify(b.messages.at(-1)).includes("tool_result")].join(" "))' "$T/solve/requests.jsonl")" \
  "2 sk-dummy-selftest claude-haiku-5-5 codemode true true low true"

scenario noop ader0
check "noop: pass"   "$(col 4)" FAIL
check "noop: turns"  "$(col 6)" 2
check "noop: cost"   "$(col 10)" 0.000215
# shellcheck disable=SC2016
check "noop: hint off" "$(node -e '
const q=require("fs").readFileSync(process.argv[1],"utf8").trim().split("\n").map(JSON.parse);
console.log(q[0].body.tools[0].description.includes("How to use it well"))' "$T/noop/requests.jsonl")" false
[ "$bad" = 0 ] && echo "selftest-ader: all ok" || echo "selftest-ader: FAILED"
exit $bad
