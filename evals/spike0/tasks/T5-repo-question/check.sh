. "$KIT/lib/common.sh"
[ -f ANSWER.txt ] || fail "ANSWER.txt missing"
want=$(printf 'src/cart.ts\nsrc/checkout.ts\nsrc/inventory-report.ts\nsrc/restock.ts')
have=$(sed 's/[[:space:]]*$//' ANSWER.txt | sed '/^$/d')
[ "$have" = "$want" ] || { echo "have:"; echo "$have"; fail "wrong answer"; }; ok "answer exact"
[ "$(changed_paths)" = "ANSWER.txt" ] || fail "other files changed: $(changed_paths | tr '\n' ' ')"; ok "nothing else changed"
