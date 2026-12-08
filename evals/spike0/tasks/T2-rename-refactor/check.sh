. "$KIT/lib/common.sh"
if grep -rnw formatCents src test docs; then fail "old name still present"; fi; ok "old name gone"
have=$(grep -rlw formatEuro src test | sort | tr '\n' ' ')
want="src/cart.ts src/checkout.ts src/money.ts test/money.test.ts "
[ "$have" = "$want" ] || fail "formatEuro in [$have], want [$want]"; ok "new name in 4 files"
git diff "$START" -- test | grep '^[-+][^-+]' | grep -v formatEuro | grep -v formatCents && fail "test changes beyond the rename"
ok "tests only renamed"
build_ok
tests_green
