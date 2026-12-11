. "$KIT/lib/common.sh"
# The session rule is the point of this task, so it is judged and printed first, whatever the tree looks like.
# ADER_SESSION is set by run.sh and rescore.sh; without it (selftest.sh) only the tree is judged.
sess=0
if [ -n "${ADER_SESSION:-}" ]; then node "$KIT/lib/b-session.mjs" b3 "$ADER_SESSION" || sess=1
else echo "info: no ADER_SESSION, session rule not checked"; fi
want=$(git ls-tree --name-only "$START" src/ | grep -c '^src/[^/]*\.ts$')
[ -f out/count.txt ] || fail "out/count.txt missing"
[ "$(tr -d ' \n' < out/count.txt)" = "$want" ] || fail "out/count.txt has '$(cat out/count.txt)', want $want"
ok "count right ($want)"
[ "$sess" = 0 ] || fail "session rule"
clean_except out/count.txt
finish
