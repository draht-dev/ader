// Summarise one draht --mode json event log. Usage: node metrics.mjs run.jsonl
// `input` is the uncached prompt part only (usage.input = Anthropic input_tokens); cacheRead and cacheWrite are separate.
// Same definition as lib/metrics-ader.mjs, so input + cacheRead + output compares between draht and ader.
import { readFileSync } from "node:fs";
import { chargeNano, formatNano } from "./dollars.mjs";
import { repeatedKey } from "./repeated-key.mjs";
// A record that cannot be read, or a charge that is not a cost, is an unknown cost, never 0: say so and exit nonzero (run.sh stops).
const fail = (message) => { console.log(JSON.stringify({ metricsError: `${process.argv[2]}: ${message}` })); process.exit(1); };
const r = { turns: 0, input: 0, output: 0, cacheRead: 0, cacheWrite: 0, costUsd: 0, costNano: "0", toolCalls: {}, toolErrors: 0, codemodeFailed: 0, stopReason: null, errorMessage: null };
let nano = 0n;
for (const line of readFileSync(process.argv[2], "utf8").split("\n")) {
  // Every non-blank line is a record (an indented or space-led one too); one that cannot be read may hold the cost.
  if (line.trim() === "") continue;
  let e; try { e = JSON.parse(line); } catch { fail("an event record is not valid JSON, so the cost of the run is not known"); }
  if (e === null || typeof e !== "object" || Array.isArray(e)) fail("an event record is not a JSON object, so the cost of the run is not known");
  // A key twice in one record is read as its last value by JSON.parse: which of two costs was meant cannot be said.
  const again = repeatedKey(line);
  if (again !== null) fail(`an event record has the field "${again}" twice, so it cannot be read`);
  if (e.type === "turn_end") r.turns++;
  if (e.type === "message_end" && e.message?.role === "assistant") {
    const u = e.message.usage ?? {};
    r.input += u.input ?? 0; r.output += u.output ?? 0; r.cacheRead += u.cacheRead ?? 0; r.cacheWrite += u.cacheWrite ?? 0;
    // No cost field at all counts as 0, as before; a field that is there but not a cost is unknown.
    if (u.cost?.total !== undefined) { try { nano += chargeNano(u.cost.total); } catch (err) { fail(`an unreadable charge (${err.message})`); } }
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
