. "$KIT/lib/common.sh"
clean_except out/downtime.json
[ -f out/downtime.json ] || fail "missing downtime.json"
d=$(mktemp -d) || fail "cannot unpack incidents"
trap 'rm -rf "$d"' EXIT
git archive "$START" data/incidents | tar -x -C "$d" || fail "missing original incidents"
node "$KIT/lib/t12-reference.mjs" check "$d" || fail "wrong downtime"
finish
