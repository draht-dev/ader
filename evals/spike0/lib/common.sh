# Sourced by check.sh scripts. Runs inside the task workdir; START is the initial commit.
START=start
fail() { echo "FAIL: $*"; exit 1; }
ok() { echo "ok: $*"; }
tests_green() { bun test >/tmp/.spike-test.$$ 2>&1 || { tail -20 /tmp/.spike-test.$$; rm -f /tmp/.spike-test.$$; fail "bun test"; }; rm -f /tmp/.spike-test.$$; ok "bun test"; }
build_ok() { bun build ./src/index.ts --target=bun --outdir="$(mktemp -d)" >/dev/null 2>&1 || fail "bun build"; ok "bun build"; }
unchanged() { git diff --quiet "$START" -- "$@" || fail "changed: $(git diff --name-only "$START" -- "$@" | tr '\n' ' ')"; ok "unchanged: $*"; }
# All changed, added or deleted paths vs START (tracked + untracked, minus ignored), sorted.
changed_paths() { { git diff --name-only "$START"; git ls-files --others --exclude-standard; } | sort -u; }
