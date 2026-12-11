. "$KIT/lib/common.sh"
want=$(git show "$START:data/transfers.log" | node "$KIT/lib/b1-reference.mjs" /dev/stdin)
node "$KIT/lib/b1-check.mjs" "$want" || fail "wrong or missing answer"
ok "answer right"
unchanged data
clean_except out/answer.json
finish
