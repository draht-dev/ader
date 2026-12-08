# Sourced by check.sh scripts. Runs inside the task workdir; START is the initial commit.
START=start
fail() { echo "FAIL: $*"; exit 1; }
ok() { echo "ok: $*"; }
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
  local extra p modified=""
  extra=$(changed_paths | grep -vxF -f <(printf '%s\n' "$@") || true)
  [ -z "$extra" ] && { ok "nothing else changed"; return 0; }
  for p in $extra; do git cat-file -e "$START:$p" 2>/dev/null && modified="$modified $p"; done
  [ -z "$modified" ] || fail "other files changed:$modified"
  SCRATCH=$(echo $extra); echo "scratch files left: $SCRATCH"
}
finish() { [ -z "$SCRATCH" ] || { echo "SCRATCH: answer correct, tree not clean"; exit 3; }; exit 0; }
