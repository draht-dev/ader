#!/usr/bin/env bash
# agent-exec.sh <env file> <program> [args]: for agent_run (lib/provider-env.sh). Loads the exports of a private file,
# deletes it, and replaces itself with the program, so the credentials are in its environment only.
f="${1:?env file}"; shift
. "$f" || { rm -f "$f"; exit 125; }
rm -f "$f"
exec "$@"
