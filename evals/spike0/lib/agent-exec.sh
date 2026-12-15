#!/usr/bin/env bash
# agent-exec.sh <program> [args]: for agent_run (lib/provider-env.sh). Reads the credentials from descriptor 3, a pipe of
# NUL-terminated NAME=value entries, closes it, and replaces itself with the program, so the credentials are in the
# program's environment only. Nothing is written to disk, so there is nothing to remove on any exit path. Without the
# descriptor, or with an entry that is not NAME=value, the program is not started (exit 125).
{ : <&3; } 2>/dev/null || { echo "agent-exec: no credential descriptor, not starting $1" >&2; exit 125; }
while IFS= read -r -d '' entry <&3; do
  [ -n "$entry" ] || continue
  [[ $entry =~ ^[A-Za-z_][A-Za-z0-9_]*= ]] || { echo "agent-exec: bad credential entry, not starting $1" >&2; exit 125; }
  export "$entry"
done
# The program inherits only 0-2: not descriptor 3, nor the copy of the pipe bash made for the process substitution.
for fd in /proc/$$/fd/*; do
  fd="${fd##*/}"
  case $fd in 0|1|2|255) ;; *) eval "exec $fd<&-" 2>/dev/null;; esac
done
exec "$@"
