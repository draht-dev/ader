// Session-log rules of B3 and B4. Usage: node b-session.mjs <b3|b4> <session.jsonl>   Exit 0 pass, 1 fail.
// The log lines are written by crates/core (type session, user, assistant, tool_result, summary).
//   b3: summary exit "ok"; exactly one script failed (is_error tool_result) and it is the time limit,
//       named as budget.script_s. A script failing for any other reason, or a second timeout, fails the run.
//   b4: summary exit "budget_exceeded" (exit_code 3, budget_exceeded true); no tool_result is logged after the
//       assistant turn that crossed budget.tokens, and every script that started is one of those before it;
//       wall time at most B4_MAX_WALL_S (default 60). The turn that crossed is reported, not required.
import { existsSync, readFileSync } from "node:fs";
const [kind, file] = process.argv.slice(2);
if (!["b3", "b4"].includes(kind) || !file) { console.error("usage: b-session.mjs <b3|b4> <session.jsonl>"); process.exit(2); }
const lines = (existsSync(file) ? readFileSync(file, "utf8").split("\n") : []).filter((l) => l.startsWith("{")).map((l) => JSON.parse(l));
const head = lines.find((l) => l.type === "session"), summary = lines.findLast((l) => l.type === "summary");
const problems = [];
const say = (m) => console.log(m);
if (!head) problems.push("no session line");
if (!summary) problems.push("no summary line (run killed or ader died before finishing)");

if (kind === "b3" && summary) {
  const results = lines.filter((l) => l.type === "tool_result"), failed = results.filter((l) => l.is_error);
  say(`info: exit ${summary.exit}, ${results.length} scripts, ${failed.length} failed`);
  if (summary.exit !== "ok") problems.push(`exit is ${summary.exit}, want ok`);
  if (failed.length !== 1) problems.push(`${failed.length} scripts failed, want exactly 1`);
  else {
    const text = String(failed[0].content);
    say(`info: failed script says: ${text.split("\n").slice(0, 2).join(" | ")}`);
    if (!/time limit/i.test(text) || !text.includes("budget.script_s")) problems.push("the failure is not the script time limit naming budget.script_s");
  }
}
if (kind === "b4" && summary) {
  const limit = head?.config?.tokens, maxWall = Number(process.env.B4_MAX_WALL_S ?? 60);
  let used = 0, crossed = -1, turn = 0;
  lines.forEach((l, i) => {
    if (l.type !== "assistant" && l.type !== "failed_call") return;
    turn++;
    // billed_tokens is what ader counted against the budget (a provider total can be all there is); logs from before it hold the parts.
    used += typeof l.billed_tokens === "number" ? l.billed_tokens : Object.values(l.usage ?? {}).reduce((a, n) => a + (typeof n === "number" ? n : 0), 0);
    if (crossed < 0 && used >= limit) { crossed = i; say(`info: budget ${limit} crossed at model call ${turn} (${used} tokens)`); }
  });
  const before = lines.filter((l, i) => l.type === "tool_result" && crossed >= 0 && i < crossed).length;
  const after = lines.filter((l, i) => l.type === "tool_result" && (crossed < 0 || i > crossed)).length;
  say(`info: exit ${summary.exit} (code ${summary.exit_code}), ${summary.scripts} scripts started, ${after} logged after the crossing, wall ${Number(summary.wall_s).toFixed(1)} s`);
  if (summary.exit !== "budget_exceeded" || summary.exit_code !== 3 || summary.budget_exceeded !== true) problems.push(`exit ${summary.exit}/${summary.exit_code}, budget_exceeded=${summary.budget_exceeded}; want budget_exceeded/3/true`);
  if (crossed < 0) problems.push("no turn crossed the budget");
  if (after > 0) problems.push(`${after} script result(s) after the crossing`);
  if (crossed >= 0 && summary.scripts !== before) problems.push(`${summary.scripts} scripts started but ${before} ran before the crossing`);
  if (!(Number(summary.wall_s) <= maxWall)) problems.push(`wall time ${summary.wall_s} s over ${maxWall} s`);
}
for (const p of problems) say(`FAIL: ${p}`);
process.exit(problems.length ? 1 : 0);
