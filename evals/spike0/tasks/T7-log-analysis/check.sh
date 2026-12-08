. "$KIT/lib/common.sh"
[ -f out/slow.json ] || fail "out/slow.json missing"
want=$(node "$KIT/lib/t7-reference.mjs" data/access.log)
node -e 'const a=JSON.parse(require("fs").readFileSync("out/slow.json","utf8")),b=JSON.parse(process.argv[1]);const n=x=>JSON.stringify(x.map(r=>({path:r.path,p95_ms:r.p95_ms,count:r.count})));if(!Array.isArray(a)||n(a)!==n(b)){console.log("have",JSON.stringify(a));console.log("want",JSON.stringify(b));process.exit(1)}' "$want" || fail "wrong result"
ok "result exact"
other=$(changed_paths | grep -v '^out/slow.json$' || true)
[ -z "$other" ] || fail "other files changed: $(echo $other)"; ok "nothing else changed"
