. "$KIT/lib/common.sh"
[ -f ANSWER.txt ] || fail "ANSWER.txt missing"
# Expected answer comes from the generator, never from the working tree.
want=$(node "$KIT/lib/t9-gen.mjs" answer | sed '/^$/d')
have=$(sed 's/[[:space:]]*$//' ANSWER.txt | sed '/^$/d')
if [ "$have" != "$want" ]; then
  missing=$(comm -13 <(echo "$have" | LC_ALL=C sort -u) <(echo "$want" | LC_ALL=C sort -u))
  extra=$(comm -23 <(echo "$have" | LC_ALL=C sort -u) <(echo "$want" | LC_ALL=C sort -u))
  echo "missing: $(echo -n "$missing" | grep -c .), extra: $(echo -n "$extra" | grep -c .)"
  echo "$missing" | head -3 | sed 's/^/  missing /'; echo "$extra" | head -3 | sed 's/^/  extra   /'
  [ -n "$missing$extra" ] || echo "  (same lines, wrong order or duplicates)"
  fail "wrong answer"
fi
ok "answer exact"
[ "$(changed_paths)" = "ANSWER.txt" ] || fail "other files changed: $(changed_paths | tr '\n' ' ')"; ok "nothing else changed"
