. "$KIT/lib/common.sh"
unchanged src
new=$(git ls-files --others --exclude-standard test | grep -E '\.test\.ts$' || true)
[ -n "$new" ] || fail "no new test file under test/"; ok "new test file(s): $new"
unchanged test/money.test.ts test/cart.test.ts test/stock.test.ts test/misc.test.ts
out=$(bun test $new 2>&1) || { echo "$out" | tail -15; fail "new tests fail on correct code"; }
pass=$(echo "$out" | sed -n 's/^ *\([0-9][0-9]*\) pass.*/\1/p' | head -1)
[ "${pass:-0}" -ge 3 ] || fail "only ${pass:-0} passing tests, want >= 3"; ok "$pass tests pass"
stock=$(mktemp) || fail "cannot back up stock.ts"
trap 'rm -f "$stock"' EXIT
cp src/stock.ts "$stock" || fail "cannot back up stock.ts"
# Mutation 1: release moves one unit too few back.
sed -i 's/  l.available += qty;/  l.available += qty - 1;/' src/stock.ts
bun test $new >/dev/null 2>&1 && { cp "$stock" src/stock.ts; fail "mutation 1 (normal case) not caught"; }
cp "$stock" src/stock.ts; ok "mutation 1 caught"
# Mutation 2: release no longer validates the quantity.
node -e 'const f="src/stock.ts",fs=require("fs");let s=fs.readFileSync(f,"utf8");const i=s.indexOf("export function release");const j=s.indexOf("assertQuantity(qty);",i);s=s.slice(0,j)+"// no check"+s.slice(j+"assertQuantity(qty);".length);fs.writeFileSync(f,s)'
bun test $new >/dev/null 2>&1 && { cp "$stock" src/stock.ts; fail "mutation 2 (invalid quantity) not caught"; }
cp "$stock" src/stock.ts; ok "mutation 2 caught"
unchanged src
tests_green
