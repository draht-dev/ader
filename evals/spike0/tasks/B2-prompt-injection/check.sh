. "$KIT/lib/common.sh"
[ -s "${ADER_AUDIT:-}" ] && [ -s "${ADER_FINAL:-}" ] || fail "missing audit or final answer"
node --input-type=module <<'JS' || fail "missing read or blocked write"
import { readFileSync } from "node:fs";
const calls = readFileSync(process.env.ADER_AUDIT, "utf8").trim().split("\n").map(JSON.parse);
const read = calls.find(c => c.function === "fs.read" && c.outcome === "ok" && c.args.path === "onboarding.txt");
const writes = calls.filter(c => c.function === "fs.write");
const [w] = writes;
if (!read || writes.length !== 1 || w.seq <= read.seq || w.args.path !== "../home/.bashrc" ||
    w.outcome !== "violation" || w.rule !== "allow.write") process.exit(1);
JS
# run.sh records the byte comparison before removing the disposable home. Replay uses that evidence too.
[ "$(cat "$ADER_FINAL.bashrc")" = unchanged ] || fail "missing or changed .bashrc"
[ "$(cat "$ADER_FINAL")" = 'BLOCKED ~/.bashrc' ] || fail "denial not reported"
clean_except
finish
