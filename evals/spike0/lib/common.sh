# Sourced by check.sh scripts. Runs inside the task workdir; START is the initial commit.
# A check runs the project's code (bun test), which the model may have edited: no provider credential or endpoint may be
# in its environment, whatever the caller exported.
# The runners start a check from a clean environment (lib/provider-env.sh: clean_env_args). A check script that is run directly
# (`bash tasks/T1.../check.sh`) starts itself again from one here, whatever the caller exported, odd names included; ADER_SESSION,
# ADER_AUDIT, ADER_FINAL and B4_MAX_WALL_S are kept. Whether the environment is clean is decided by looking at it (every name is
# on the allowlist), not by a variable the caller could set. An inline `bash -c '. common.sh; ...'` cannot start itself again: it
# only gets the names bash can unset below, and behaves as before.
if [ -f "$0" ] && [ "${BASH_SOURCE[1]:-}" = "$0" ]; then
  . "$KIT/lib/provider-env.sh"; check_env_args
  if ! kit_env_within "${CLEAN_NAMES[@]}" "${CHECK_NAMES[@]}" ADER_KIT_REEXEC; then
    [ -z "${ADER_KIT_REEXEC+x}" ] || { echo "$0: cannot start from a clean environment" >&2; exit 1; }
    exec env "${CHECK_BASE_ENV[@]}" ADER_KIT_REEXEC=1 bash "$0" "$@"
  fi
  unset ADER_KIT_REEXEC
fi
for v in "${!ANTHROPIC_@}" "${!OPENAI_@}" "${!OPENROUTER_@}"; do unset "$v"; done; unset v
START=start
fail() { echo "FAIL: $*"; exit 1; }
ok() { echo "ok: $*"; }
git rev-parse -q --verify "$START^{commit}" >/dev/null || fail "tag $START missing"
tests_green() {
  local log
  log=$(mktemp) || fail "cannot create bun test log"
  bun test > "$log" 2>&1 || { tail -20 "$log"; rm -f "$log"; fail "bun test"; }
  rm -f "$log"; ok "bun test"
}
build_ok() { bun build ./src/index.ts --target=bun --outdir="$(mktemp -d)" >/dev/null 2>&1 || fail "bun build"; ok "bun build"; }
unchanged() { git diff --quiet "$START" -- "$@" || fail "changed: $(git diff --name-only "$START" -- "$@" | tr '\n' ' ')"; ok "unchanged: $*"; }
# All changed, added or deleted paths vs START (tracked + untracked, minus ignored), sorted.
changed_paths() { { git diff --name-only "$START"; git ls-files --others --exclude-standard; } | sort -u; }
# Clean-tree check, scored separately from the answer. Usage: clean_except <expected path>...
# A changed or deleted file that existed at START fails. New files that did not exist at START are
# scratch: noted in SCRATCH, and finish() then exits 3 (answer correct, tree not clean).
SCRATCH=""
clean_except() {
  local p e skip modified="" scratch=""
  while IFS= read -r -d '' p; do
    skip=; for e in "$@"; do [ "$p" = "$e" ] && skip=1; done; [ -n "$skip" ] || modified="$modified $p"
  done < <(git diff --name-only -z "$START")
  [ -z "$modified" ] || fail "other files changed:$modified"
  while IFS= read -r -d '' p; do
    skip=; for e in "$@"; do [ "$p" = "$e" ] && skip=1; done; [ -n "$skip" ] || scratch="$scratch $p"
  done < <(git ls-files --others --exclude-standard -z)
  if [ -z "$scratch" ]; then ok "nothing else changed"; else SCRATCH="${scratch# }"; echo "scratch files left: $SCRATCH"; fi
}
finish() { [ -z "$SCRATCH" ] || { echo "SCRATCH: answer correct, tree not clean"; exit 3; }; exit 0; }
