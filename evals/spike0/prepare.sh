#!/usr/bin/env bash
# ./prepare.sh <task> <workdir>: fresh copy of base/ with the task's setup applied, committed and tagged "start".
set -euo pipefail
KIT="$(cd "$(dirname "$0")" && pwd)"; TASK="$1"; W="$2"
# The task setup and git run project code (hooks, filters): unless the environment is already exactly the allowlist (looked at,
# not announced by a variable the caller could set), start again from a clean one.
. "$KIT/lib/provider-env.sh"; clean_env_args
if ! kit_env_within "${CLEAN_NAMES[@]}" ADER_KIT_REEXEC; then
  [ -z "${ADER_KIT_REEXEC+x}" ] || { echo "$0: cannot start from a clean environment" >&2; exit 1; }
  exec env "${CLEAN_ENV[@]}" ADER_KIT_REEXEC=1 bash "$0" "$@"
fi
unset ADER_KIT_REEXEC
[ -d "$KIT/tasks/$TASK" ] || { echo "unknown task $TASK" >&2; exit 1; }
rm -rf "$W"; mkdir -p "$W"; cp -a "$KIT/base/." "$W/"
cd "$W"; KIT="$KIT" bash "$KIT/tasks/$TASK/setup.sh"
git init -q -b main; git add -A
git -c user.name=spike -c user.email=spike@localhost commit -q -m start; git tag start
printf '.draht/\n' >> .git/info/exclude
