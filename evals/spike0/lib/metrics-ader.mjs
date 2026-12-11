// Summarise one ader session log (.ader/sessions/*.jsonl). Usage: node metrics-ader.mjs session.jsonl
// Same JSON shape as metrics.mjs, plus `exit` (ok, error, budget_exceeded, cancelled; "no_summary" when the
// run was killed before ader wrote its last line) and `cacheHitRate`.
// Token definitions match metrics.mjs: `input` is the UNCACHED prompt part only (Anthropic input_tokens,
// which draht's usage.input also is); cacheRead and cacheWrite are separate and not part of `input`.
// "Prompt tokens" is therefore input + cacheRead + cacheWrite in both. A missing or empty file gives zeros.
import { existsSync, readFileSync } from "node:fs";
const r = { turns: 0, input: 0, output: 0, cacheRead: 0, cacheWrite: 0, costUsd: 0, toolCalls: {}, toolErrors: 0, codemodeFailed: 0, stopReason: null, errorMessage: null, exit: "no_session", cacheHitRate: null };
const file = process.argv[2];
let unpriced = 0;
for (const line of existsSync(file) ? readFileSync(file, "utf8").split("\n") : []) {
  if (!line.startsWith("{")) continue;
  let e; try { e = JSON.parse(line); } catch { continue; }
  if (e.type === "session") r.exit = "no_summary";
  if (e.type === "assistant") {
    r.turns++;
    const u = e.usage ?? {};
    r.input += u.input ?? 0; r.output += u.output ?? 0; r.cacheRead += u.cache_read ?? 0; r.cacheWrite += u.cache_write ?? 0;
    if (typeof e.cost_usd === "number") r.costUsd += e.cost_usd; else unpriced++;
    r.stopReason = e.stop_reason ?? r.stopReason;
    for (const b of e.blocks ?? []) if (b.type === "tool_use") r.toolCalls[b.name] = (r.toolCalls[b.name] ?? 0) + 1;
  }
  // The script outcome is the tool result; is_error covers failed scripts, refused calls and unknown tools.
  if (e.type === "tool_result" && e.is_error) { r.toolErrors++; r.codemodeFailed++; }
  if (e.type === "summary") { r.exit = e.exit ?? r.exit; r.errorMessage = e.error ?? null; }
}
const prompt = r.input + r.cacheRead + r.cacheWrite;
r.cacheHitRate = prompt > 0 ? Math.round((r.cacheRead / prompt) * 1e4) / 1e4 : null;
r.costUsd = Math.round(r.costUsd * 1e6) / 1e6;
// ader prices only models it knows; an unpriced turn counts as $0 and would silently defeat run.sh's budget stop.
if (unpriced) console.error(`metrics-ader: ${unpriced} turn(s) without cost_usd (unknown model), cost is understated`);
console.log(JSON.stringify(r));
