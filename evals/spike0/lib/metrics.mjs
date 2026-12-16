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
// A draht log is a known cost only when each assistant turn carries its own charge in its message_end: a turn that was started and
// never ended, a turn_end with no message_end behind it, or a log with no record at all (draht died or was cut off) may have been
// billed and says nothing, which is not 0.
let records = 0, charged = 0, assistantEnds = 0, assistantStarts = 0, agentStarts = 0, agentEnds = 0, turnStarts = 0;
for (const line of readFileSync(process.argv[2], "utf8").split("\n")) {
  // Every non-blank line is a record (an indented or space-led one too); one that cannot be read may hold the cost.
  if (line.trim() === "") continue;
  let e; try { e = JSON.parse(line); } catch { fail("an event record is not valid JSON, so the cost of the run is not known"); }
  if (e === null || typeof e !== "object" || Array.isArray(e)) fail("an event record is not a JSON object, so the cost of the run is not known");
  // A key twice in one record is read as its last value by JSON.parse: which of two costs was meant cannot be said.
  const again = repeatedKey(line);
  if (again !== null) fail(`an event record has the field "${again}" twice, so it cannot be read`);
  records++;
  if (e.type === "turn_end") r.turns++;
  if (e.type === "turn_start") turnStarts++;
  if (e.type === "agent_start") agentStarts++;
  if (e.type === "agent_end") agentEnds++;
  if (e.type === "message_start" && e.message?.role === "assistant") assistantStarts++;
  if (e.type === "message_end" && e.message?.role === "assistant") {
    const u = e.message.usage ?? {};
    r.input += u.input ?? 0; r.output += u.output ?? 0; r.cacheRead += u.cacheRead ?? 0; r.cacheWrite += u.cacheWrite ?? 0;
    // No cost field at all counts as 0, as before; a field that is there but not a cost is unknown.
    assistantEnds++;
    // draht answers a failed request with a message of zero usage (agent.ts EMPTY_USAGE): the request may have been billed.
    if (e.message.stopReason === "error" || e.message.stopReason === "aborted" || e.message.errorMessage) fail("an assistant turn ended in a failure whose usage draht fills with zeros, so what it cost is not known");
    if (u.cost?.total === undefined) fail("an assistant turn has no charge in its message_end, so what it cost is not known");
    try { nano += chargeNano(u.cost.total); charged++; } catch (err) { fail(`an unreadable charge (${err.message})`); }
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
if (records === 0) fail("the log holds no event, so draht ended before it reported anything and the cost of the run is not known");
// A charge is read from message_end only (not from message_update), so a log without one holds no known cost.
if (assistantEnds === 0) fail("the log holds no assistant turn with its charge in a message_end, so the cost of the run is not known");
if (assistantEnds < r.turns || assistantEnds < assistantStarts || r.turns < turnStarts || agentEnds < agentStarts) fail("the log is interrupted: a turn started or ended without its message_end charge, so the cost of the run is not known");
r.costNano = String(nano); r.costUsd = Number(formatNano(nano));
console.log(JSON.stringify(r));
