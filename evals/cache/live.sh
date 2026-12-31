#!/usr/bin/env bash
# Measures the prompt cache against a real provider, in one session of the line mode:
#   turns of one task, several prompts, a switch to another model and back, and a pause.
# Usage: ANTHROPIC_API_KEY=... ADER=target/debug/ader evals/cache/live.sh <5m|1h> <pause seconds> [model] [other model]
# Prints the cache report as one line of JSON, then as text. Costs a few cents at most with the default models.
set -eu
ttl=$1 pause=$2 model=${3:-anthropic/claude-haiku-5-5} other=${4:-anthropic/claude-sonnet-5-6}
ader=$(realpath "${ADER:-target/debug/ader}")
dir=$(mktemp -d "${TMPDIR:-/tmp}/ader-cache.XXXXXX")
cd "$dir"
mkdir src
for part in parser lexer printer; do
  { echo "// $part"; for i in $(seq 1 120); do echo "export const ${part}_$i = (x) => x * $i + ${#part};"; done; } > "src/$part.js"
done
# Of its own, so that a run cannot read what the run before it left in the cache.
echo "Project $(basename "$dir"). Answer in one short sentence." > AGENTS.md
export ADER_CONFIG_HOME="$dir/config"
touch running
{
  echo "Read src/parser.js and tell me how many constants it exports."
  echo "Read src/lexer.js too. What does lexer_7(2) return?"
  echo "/model $other"
  echo "Read src/printer.js. What does printer_3(1) return?"
  echo "/model $model"
  echo "What does parser_5(1) return?"
  # The pause counts from the start of the session, so take a minute more than the time without a request.
  sleep "$pause"
  echo "And lexer_9(1)?"
  echo "/exit"
  # `script` ends with its input; what is queued has to be answered first.
  while [ -e running ]; do sleep 1; done
} | {
  script -qec "'$ader' --model '$model' --effort low --cache-ttl '$ttl'; rm -f running" /dev/null
} > screen.txt 2>&1 || true
rm -f running
"$ader" --cache-report --mode json
"$ader" --cache-report
echo "session: $dir"
