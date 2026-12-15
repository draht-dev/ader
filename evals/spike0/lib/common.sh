# Sourced by check.sh scripts. Runs inside the task workdir; START is the initial commit.
# A check runs the project's code (bun test), which the model may have edited: no provider credential or endpoint may be
# in its environment, whatever the caller exported.
# bash cannot unset a name with a `-` or a `.`, so the names are read by node and the check is started again without them.
_js='const k = Object.keys(process.env).filter((n) => /^(ANTHROPIC|OPENAI|OPENROUTER)_/.test(n)); process.stdout.write(k.map((n) => n + "\0").join("") + "END\0")'
_strip=(); _listed=
while IFS= read -r -d '' _v; do [ "$_v" = END ] && { _listed=1; continue; }; _strip+=(-u "$_v"); done < <(node -e "$_js")
[ -n "$_listed" ] || { echo "FAIL: cannot list the provider credentials in the check's environment"; exit 1; }
if [ ${#_strip[@]} -gt 0 ]; then
  [ -z "${SPIKE_STRIPPED:-}" ] || { echo "FAIL: a provider credential could not be removed from the check's environment"; exit 1; }
  exec env "${_strip[@]}" SPIKE_STRIPPED=1 bash "${BASH_SOURCE[${#BASH_SOURCE[@]}-1]}" "$@"
fi
unset _js _strip _listed _v
START=start
fail() { echo "FAIL: $*"; exit 1; }
ok() { echo "ok: $*"; }
git rev-parse -q --verify "$START^{commit}" >/dev/null || fail "tag $START missing"
tests_green() { bun test >/tmp/.spike-test.$$ 2>&1 || { tail -20 /tmp/.spike-test.$$; rm -f /tmp/.spike-test.$$; fail "bun test"; }; rm -f /tmp/.spike-test.$$; ok "bun test"; }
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
