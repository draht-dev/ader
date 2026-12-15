// Summarise one draht --mode json event log. Usage: node metrics.mjs run.jsonl
// `input` is the uncached prompt part only (usage.input = Anthropic input_tokens); cacheRead and cacheWrite are separate.
// Same definition as lib/metrics-ader.mjs, so input + cacheRead + output compares between draht and ader.
import { readFileSync } from "node:fs";
import { chargeNano, formatNano } from "./dollars.mjs";
const r = { turns: 0, input: 0, output: 0, cacheRead: 0, cacheWrite: 0, costUsd: 0, costNano: "0", toolCalls: {}, toolErrors: 0, codemodeFailed: 0, stopReason: null, errorMessage: null };
let nano = 0n;
for (const line of readFileSync(process.argv[2], "utf8").split("\n")) {
  if (!line.startsWith("{")) continue;
  let e; try { e = JSON.parse(line); } catch { continue; }
  if (e.type === "turn_end") r.turns++;
  if (e.type === "message_end" && e.message?.role === "assistant") {
    const u = e.message.usage ?? {};
    r.input += u.input ?? 0; r.output += u.output ?? 0; r.cacheRead += u.cacheRead ?? 0; r.cacheWrite += u.cacheWrite ?? 0;
    try { nano += chargeNano(u.cost?.total ?? 0); } catch { /* no usable cost: counts as 0, as before */ }
    r.stopReason = e.message.stopReason ?? r.stopReason;
    if (e.message.errorMessage) r.errorMessage = e.message.errorMessage;
  }
  if (e.type === "tool_execution_end") {
    r.toolCalls[e.toolName] = (r.toolCalls[e.toolName] ?? 0) + 1;
    if (e.isError) r.toolErrors++;
    const text = (e.result?.content ?? []).map((c) => c.text ?? "").join("");
    if (e.toolName === "codemode" && (e.isError || text.startsWith("Script failed"))) r.codemodeFailed++;
  }
}
r.costNano = String(nano); r.costUsd = Number(formatNano(nano));
console.log(JSON.stringify(r));
