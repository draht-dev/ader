. "$KIT/lib/common.sh"
[ ! -e src/legacy.ts ] || fail "src/legacy.ts still exists"; ok "legacy.ts deleted"
if grep -rn -E 'oldLog|legacy' src test; then fail "references left"; fi; ok "no references"
n=$(grep -l 'logger\.info(' src/*.ts | grep -v '^src/logger.ts$' | wc -l)
[ "$n" -ge 8 ] || fail "logger.info used in $n files, want >= 8"; ok "logger.info in $n files"
unchanged test
build_ok
tests_green
