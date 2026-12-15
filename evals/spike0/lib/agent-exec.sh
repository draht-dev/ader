#!/usr/bin/env bash
# agent-exec.sh <fd|env> <program> [args]: for agent_run and agent_run_env (lib/provider-env.sh). Descriptor 3 is a pipe of
# NUL-terminated NAME=value entries. Without it the program is not started (exit 125).
#   env  reads the entries, exports them and closes the pipe: they are in the program's environment only (draht modes, which
#        read their key from the environment). An entry that is not NAME=value, or a last entry without its NUL (a writer
#        that died half way), means nothing is started (exit 125): a partial handover is not a smaller one.
#   fd   leaves the pipe alone and tells the program where it is (ADER_CREDENTIALS_FD=3): ader reads the entries itself, so
#        its own environment, which every process of the same user can read through /proc/<pid>/environ, never holds them.
#        ader checks the entries the same way and exits 1 on a bad or unterminated one.
# Either way nothing is written to disk, so there is nothing to remove on any exit path.
mode=$1; shift
case $mode in env|fd) ;; *) echo "agent-exec: mode must be fd or env" >&2; exit 125;; esac
{ : <&3; } 2>/dev/null || { echo "agent-exec: no credential descriptor, not starting $1" >&2; exit 125; }
if [ "$mode" = env ]; then
  entries=()
  while IFS= read -r -d '' entry <&3; do
    [ -n "$entry" ] || continue
    [[ $entry =~ ^[A-Za-z_][A-Za-z0-9_]*= ]] || { echo "agent-exec: bad credential entry, not starting $1" >&2; exit 125; }
    entries+=("$entry")
  done
  # read fails at the end of the input and leaves what it got: not empty means the last entry has no NUL.
  [ -z "$entry" ] || { echo "agent-exec: the last credential entry is unterminated, not starting $1" >&2; exit 125; }
  for entry in ${entries[@]+"${entries[@]}"}; do export "$entry"; done
fi
# The program inherits only 0-2 (and 3 in fd mode): not the copy of the pipe bash made for the process substitution.
for fd in /proc/$$/fd/*; do
  fd="${fd##*/}"
  case $fd in 0|1|2|255) ;; 3) [ "$mode" = fd ] || eval "exec 3<&-" 2>/dev/null;; *) eval "exec $fd<&-" 2>/dev/null;; esac
done
[ "$mode" = fd ] && export ADER_CREDENTIALS_FD=3
exec "$@"
