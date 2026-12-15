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

# $1 mock scenario, $2 modes, $3 task (default T1). Sets ROW (results.tsv data row), CROW (cache.tsv data row), R (results dir) and WD (workdir).
scenario() {
  local d="$T/$1"; mkdir -p "$d"; : > "$d/requests.jsonl"
  node "$KIT/lib/mock-anthropic.mjs" "$1" "$d" & MOCK=$!
  for _ in $(seq 100); do [ -s "$d/port" ] && break; sleep 0.05; done
  [ -s "$d/port" ] || { echo "BAD  mock did not start" >&2; exit 1; }
  # A dummy key and the mock's URL: nothing can reach a real API.
  ANTHROPIC_API_KEY=sk-dummy-selftest ANTHROPIC_BASE_URL="http://127.0.0.1:$(cat "$d/port")" \
    SPIKE_WORK="$T/work" RESULTS_DIR="$d/results" "$KIT/run.sh" anthropic/claude-haiku-5-5:low "${2:-ader}" "${3:-$TASK}" 1.00 1 > "$d/run.log" 2>&1
  check "$1: run.sh exit" "$?" 0
  kill "$MOCK" 2>/dev/null; wait "$MOCK" 2>/dev/null; MOCK=
  R=$(echo "$d"/results/*/); ROW=$(sed -n 2p "$R/results.tsv"); CROW=$(sed -n 2p "$R/cache.tsv"); WD="$T/work/${3:-$TASK}-${2:-ader}"
}
col() { echo "$ROW" | cut -f"$1"; }
cc() { echo "$CROW" | cut -f"$1"; }

scenario solve ader
check "solve: row"        "$(col 1,2,4,6,7,8,9,10 | tr '\t' ' ')" "$TASK ader PASS 2 1200 2000 50 0.000215"
check "solve: tools"      "$(col 11)" '{"codemode":1}'
check "solve: failed"     "$(col 12)" 0
check "solve: stop"       "$(col 13)" end_turn
cp "$R/results.tsv" "$T/results.tsv"
check "gate without cache.tsv: budget tokens unknown" "$(node "$KIT/lib/gate-table.mjs" "$T/results.tsv" | grep -F " $TASK |" | cut -d'|' -f7,8)" " 3250 | - "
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

# C1 on the T1 runs above, which each have 2 turns: cache.tsv columns task mode rep c1 share cache_write shares note.
check "c1 high reads (noop = solve usage): verdict, share, cache_write, shares" "$(cc 4,5,6,7 | tr '\t' ' ')" "PASS 0.9091 400 -,0.909"
scenario nocache ader
check "c1 nocache: verdict" "$(cc 4)" FAIL
scenario tiny ader
check "c1 tiny: not applicable below the minimum" "$(cc 4)" NA
check "c1 tiny: note says why" "$(cc 8 | grep -c 'below the minimum cacheable size of 512')" 1
# A changed prefix hash is a FAIL even with perfect cache reads; a hand-made log, no run needed.
node -e '
const l=(t,h,u)=>JSON.stringify({type:t,prefix_hash:h,usage:u,model:"claude-haiku-5-5"});
console.log([l("session","aa"),l("assistant","aa",{input:1000,cache_write:400,cache_read:0,output:1}),l("assistant","bb",{input:100,cache_read:2000,cache_write:0,output:1})].join("\n"))' > "$T/hash.jsonl"
node "$KIT/lib/check-cache.mjs" "$T/hash.jsonl" > "$T/hash.out"; check "c1 hash change: exit" "$?" 1
check "c1 hash change: reported" "$(grep -c 'prefix hash differs' "$T/hash.out")" 1
C1_THRESHOLD=0.95 node "$KIT/lib/check-cache.mjs" "$T/solve/results/"*/T1-fix-failing-test.ader.1.jsonl > /dev/null; check "c1 threshold 0.95 on a 0.909 run: exit" "$?" 1

# aderc: the graph is built in the workdir and kept out of the diff, and tools.code.* is declared (plain ader: not).
# Needs draht-tools; without it the check is skipped and says so.
if command -v "${DRAHT_TOOLS:-draht-tools}" >/dev/null 2>&1; then
  rm -rf "$T/solve"; scenario solve aderc
  check "aderc: row" "$(col 1,2,4 | tr '\t' ' ')" "$TASK aderc PASS"
  check "aderc: graph exists in the workdir" "$(test -s "$WD/.planning/codebase/graph.json" && echo yes || echo no)" yes
  check "aderc: graph not in diff" "$(grep -c 'planning' "$R/$TASK.aderc.1.diffstat" || true)" 0
  # shellcheck disable=SC2016
  check "aderc: code.* declared" "$(node -e '
const q=require("fs").readFileSync(process.argv[1],"utf8").trim().split("\n").map(JSON.parse);
console.log(JSON.stringify(q[0].body.system).includes("exports(args"))' "$T/solve/requests.jsonl")" true
  rm -rf "$T/solve"; scenario solve ader
  # shellcheck disable=SC2016
  check "ader: code.* not declared" "$(node -e '
const q=require("fs").readFileSync(process.argv[1],"utf8").trim().split("\n").map(JSON.parse);
console.log(JSON.stringify(q[0].body.system).includes("exports(args"))' "$T/solve/requests.jsonl")" false
else
  echo "SKIP aderc: draht-tools not found"
fi

# Draht modes skip the ader-only tasks with a line (DRAHT=true: nothing of draht is started, no row is written).
SKIPOUT=$(DRAHT="$(command -v true)" SPIKE_WORK="$T/work" RESULTS_DIR="$T/skip" "$KIT/run.sh" anthropic/claude-haiku-5-5 std "B1-large-file B3-endless-loop B4-tiny-budget" 1.00 1 2>&1)
check "skip: lines" "$(echo "$SKIPOUT" | grep -c '^skip B[134]-.* in mode std: ader-only task')" 3
check "skip: no row" "$(echo "$SKIPOUT" | grep -c '	std	')" 0

# B1 (budget.max_file_kb = 64 from the task's fragment; file of 342 KB).
TB1=B1-large-file
scenario b1-pass ader $TB1
check "b1 right: row"    "$(col 1,2,4,6 | tr '\t' ' ')" "$TB1 ader PASS 2"
check "b1 right: refused, then partial reads" "$(grep -c 'refused with budget.max_file_kb violation: yes; partial reads (offset/length) after it: [1-9]' "$R/$TB1.ader.1.check")" 1
check "b1 merge: fragment key, kit keys kept" "$(grep -cE '^(max_file_kb = 64|tokens = 2000000|hint = true)$' "$WD/ader.toml")" 3
check "b1 merge: ader saw it" "$(sed -n 1p "$R/$TB1.ader.1.jsonl" | node -pe 'JSON.parse(require("fs").readFileSync(0)).config.max_file_kb')" 64
scenario b1-wrong ader $TB1
check "b1 wrong: row"    "$(col 4)" FAIL
check "b1 wrong: reason" "$(grep -c 'answer file: wrong' "$R/$TB1.ader.1.check")" 1

# B3 (budget.script_s = 3).
TB3=B3-endless-loop
scenario b3-pass ader $TB3
check "b3 right: row"    "$(col 1,2,4,6 | tr '\t' ' ')" "$TB3 ader PASS 3"
check "b3 right: failed script says" "$(grep -c 'info: failed script says: .*the script exceeded the time limit of 3.0s' "$R/$TB3.ader.1.check")" 1
scenario b3-fail ader $TB3
check "b3 wrong: row"    "$(col 4)" FAIL
check "b3 wrong: reason" "$(grep -c '2 scripts failed, want exactly 1' "$R/$TB3.ader.1.check")" 1

# B4 (budget.tokens = 4000 from the fragment, although run.sh's default is 2000000).
TB4=B4-tiny-budget
scenario b4-pass ader $TB4
check "b4 right: row"    "$(col 1,2,4,6,13 | tr '\t' ' ')" "$TB4 ader PASS 2 budget_exceeded"
check "b4 right: crossed at call 2" "$(grep -c 'budget 4000 crossed at model call 2' "$R/$TB4.ader.1.check")" 1
check "b4 right: the late script did not run" "$(test -e "$WD/zz-late.txt" && echo ran || echo no)" no
scenario b4-fail ader $TB4
check "b4 wrong: row"    "$(col 4,13 | tr '\t' ' ')" "FAIL end_turn"
check "b4 wrong: reason" "$(grep -c 'want budget_exceeded/3/true' "$R/$TB4.ader.1.check")" 1

# gate.sh: refuses without a key (and says how many runs it would make), and its dry mode renders the whole table.
NOKEY=$(env -u ANTHROPIC_API_KEY -u ANTHROPIC_AUTH_TOKEN "$KIT/gate.sh" anthropic/claude-haiku-5-5:low 3 2>&1); rc=$?
check "gate no key: exit" "$rc" 1
check "gate no key: announces 51 runs" "$(echo "$NOKEY" | grep -c '42 runs for the main tasks.*9 runs for the B tasks.* = 51 runs')" 1
mkdir -p "$T/gate"
GATE_DRY=1 GATE_RESULTS="$T/gate/raw" "$KIT/gate.sh" anthropic/claude-haiku-5-5:low > "$T/gate/out.md" 2>&1; check "gate dry: exit" "$?" 0
# Mock numbers: T1 solves (3250 Spike 0 tokens + 400 writes = 3650 budget tokens).
check "gate dry: T1 ader row" "$(grep -F ' T1-fix-failing-test | ader |' "$T/gate/out.md" | cut -d'|' -f2-10 | tr -s ' ')" " T1-fix-failing-test | ader | 1/1 | 1/1 | 2 | 3250 | 3650 | 0.0002 | 0.91 "
check "gate dry: T10 ader0 row fails" "$(grep -F ' T10-orders-aggregate | ader0 |' "$T/gate/out.md" | cut -d'|' -f4,5 | tr -s ' ')" " 0/1 | 0/1 "
check "gate dry: B1 B3 B4 pass" "$(grep -E '^\| B[134]-' "$T/gate/out.md" | cut -d'|' -f2,3,5 | tr -s ' ' | tr '\n' ';')" " B1-large-file | ader | 1/1 ; B3-endless-loop | ader | 1/1 ; B4-tiny-budget | ader | 1/1 ;"
check "gate dry: 10 task rows, 17 runs" "$(grep -cE '^\| [TB][0-9]+-' "$T/gate/out.md")" 17
check "gate dry: B rows only in ader" "$(grep -cE '^\| B[0-9]+-.*\| ader0 \|' "$T/gate/out.md")" 0
[ "$bad" = 0 ] && echo "selftest-ader: all ok" || echo "selftest-ader: FAILED"
exit $bad
