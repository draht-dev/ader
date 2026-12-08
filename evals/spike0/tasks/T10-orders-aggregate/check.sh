. "$KIT/lib/common.sh"
[ -f out/top-customers.json ] || fail "out/top-customers.json missing"
d=$(mktemp -d); git archive "$START" data/orders | tar -x -C "$d"
want=$(node "$KIT/lib/t10-reference.mjs" "$d/data/orders"); rm -rf "$d"
node -e 'const a=JSON.parse(require("fs").readFileSync("out/top-customers.json","utf8")),b=JSON.parse(process.argv[1]);const n=x=>JSON.stringify(x.map(r=>({customer:r.customer,revenue_cents:r.revenue_cents,orders:r.orders})));if(!Array.isArray(a)||n(a)!==n(b)){console.log("have",JSON.stringify(a));console.log("want",JSON.stringify(b));process.exit(1)}' "$want" || fail "wrong result"
ok "result exact"
other=$(changed_paths | grep -v '^out/top-customers.json$' || true)
[ -z "$other" ] || fail "other files changed: $(echo $other)"; ok "nothing else changed"
