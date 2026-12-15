#!/usr/bin/env bash
# ./prepare.sh <task> <workdir>: fresh copy of base/ with the task's setup applied, committed and tagged "start".
set -euo pipefail
KIT="$(cd "$(dirname "$0")" && pwd)"; TASK="$1"; W="$2"
# The task setup and git run project code (hooks, filters): when started directly, start again from a clean environment.
if [ -z "${ADER_KIT_CLEAN:-}" ]; then
  . "$KIT/lib/provider-env.sh"; clean_env_args
  exec env "${CLEAN_ENV[@]}" ADER_KIT_CLEAN=1 bash "$0" "$@"
fi
[ -d "$KIT/tasks/$TASK" ] || { echo "unknown task $TASK" >&2; exit 1; }
rm -rf "$W"; mkdir -p "$W"; cp -a "$KIT/base/." "$W/"
cd "$W"; KIT="$KIT" bash "$KIT/tasks/$TASK/setup.sh"
git init -q -b main; git add -A
git -c user.name=spike -c user.email=spike@localhost commit -q -m start; git tag start
printf '.draht/\n' >> .git/info/exclude
