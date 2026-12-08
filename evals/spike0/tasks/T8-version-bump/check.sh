. "$KIT/lib/common.sh"
have=$(changed_paths | tr '\n' ' ')
[ "$have" = "CHANGELOG.md docs/README.md package.json src/version.ts " ] || fail "changed files: [$have]"; ok "exactly 4 files changed"
[ "$(node -p 'require("./package.json").version')" = "1.5.0" ] || fail "package.json version"; ok "package.json"
grep -q '"1.5.0"' src/version.ts && ! grep -q '1.4.2' src/version.ts || fail "src/version.ts"; ok "version.ts"
grep -q '^Current version: 1.5.0$' docs/README.md || fail "docs/README.md current version"
git diff "$START" -- docs/README.md | grep '^[-+][^-+]' | grep -v 'Current version' && fail "docs/README.md: other lines changed"
ok "docs/README.md"
first=$(grep -m1 '^## ' CHANGELOG.md)
[ "$first" = "## 1.5.0" ] || fail "first changelog heading is '$first'"
awk '/^## 1.5.0$/{f=1;next} /^## /{f=0} f' CHANGELOG.md | grep -q '^- ' || fail "no bullet under 1.5.0"
diff <(git show "$START:CHANGELOG.md" | sed -n '/^## 1.4.2$/,$p') <(sed -n '/^## 1.4.2$/,$p' CHANGELOG.md) >/dev/null || fail "old entries changed"
ok "changelog"
tests_green
