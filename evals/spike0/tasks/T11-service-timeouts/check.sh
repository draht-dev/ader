. "$KIT/lib/common.sh"
ref="$KIT/lib/t11-reference.mjs"
want=(); bad=()
for f in $(git ls-tree --name-only "$START" src/services/ | grep '\.ts$'); do
  if git show "$START:$f" | node "$ref" needs; then want+=("$f"); fi
  if [ ! -f "$f" ] || ! diff -q <(git show "$START:$f" | node "$ref" expect) "$f" >/dev/null; then bad+=("$f"); fi
done
echo "files needing a change: ${#want[@]}"
[ "${#bad[@]}" -eq 0 ] || fail "${#bad[@]} files differ from expected, first: ${bad[*]:0:5}"; ok "all service files match byte for byte"
clean_except "${want[@]}"
tests_green
finish
