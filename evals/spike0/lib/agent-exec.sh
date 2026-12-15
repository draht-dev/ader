#!/usr/bin/env bash
# agent-exec.sh <fd|env> <program> [args]: for agent_run and agent_run_env (lib/provider-env.sh). Descriptor 3 is a pipe of
# NUL-terminated NAME=value entries. Without it the program is not started (exit 125).
#   env  reads the entries, exports them and closes the pipe: they are in the program's environment only (draht modes, which
#        read their key from the environment). A handover that is cut off, repeats a name, carries a name that is not
#        one of HANDOVER_NAMES or is not UTF-8 means nothing is started (exit 125; lib/handover.sh): a partial handover
#        is not a smaller one.
#   fd   leaves the pipe alone and tells the program where it is (ADER_CREDENTIALS_FD=3): ader reads the entries itself, so
#        its own environment, which every process of the same user can read through /proc/<pid>/environ, never holds them.
#        ader checks the entries by the same rules and exits 1 on a refused one. It reads descriptor 3 itself, to its end;
#        the drained pipe stays open in ader (safe Rust cannot close it) and holds no byte for what ader starts.
# Either way nothing is written to disk, so there is nothing to remove on any exit path.
. "${BASH_SOURCE[0]%/*}/handover.sh"
mode=$1; shift
case $mode in env|fd) ;; *) echo "agent-exec: mode must be fd or env" >&2; exit 125;; esac
{ : <&3; } 2>/dev/null || { echo "agent-exec: no credential descriptor, not starting $1" >&2; exit 125; }
if [ "$mode" = env ]; then
  handover_read 3 || { echo "agent-exec: the credential handover is refused (${HANDOVER_WHY}), not starting $1" >&2; exit 125; }
  for entry in ${HANDOVER_ENTRIES[@]+"${HANDOVER_ENTRIES[@]}"}; do export "$entry"; done
fi
# The program inherits only 0-2 (and 3 in fd mode): not the copy of the pipe bash made for the process substitution.
for fd in /proc/$$/fd/*; do
  fd="${fd##*/}"
  case $fd in 0|1|2|255) ;; 3) [ "$mode" = fd ] || eval "exec 3<&-" 2>/dev/null;; *) eval "exec $fd<&-" 2>/dev/null;; esac
done
[ "$mode" = fd ] && export ADER_CREDENTIALS_FD=3
exec "$@"
