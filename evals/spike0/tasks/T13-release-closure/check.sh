. "$KIT/lib/common.sh"
# Derive both the allowed paths and their content from the original manifests.
d=$(mktemp -d) || fail "cannot unpack manifests"
trap 'rm -rf "$d"' EXIT
git archive "$START" changes.json manifests | tar -x -C "$d" || fail "missing original manifests"
allowed=$(node "$KIT/lib/t13-reference.mjs" check "$d") || fail "wrong release set or manifest"
mapfile -t paths <<< "$allowed"
clean_except "${paths[@]}"
finish
