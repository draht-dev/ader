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
// draht puts the cumulative usage of the message under way at message_update.usage (json-event.ts), and the final one at
// message_end: of each field of one turn the larger counts, so that a final usage of zero after an update of 0.5 is 0.5.
let update = null;
const takeUpdate = (u) => {
  let n; try { n = chargeNano(u.cost?.total ?? 0); } catch (err) { fail(`an unreadable charge in a message_update (${err.message})`); }
  const num = (v) => (typeof v === "number" && Number.isFinite(v) ? v : 0);
  update = update === null ? { input: num(u.input), output: num(u.output), cacheRead: num(u.cacheRead), cacheWrite: num(u.cacheWrite), nano: n }
    : { input: Math.max(update.input, num(u.input)), output: Math.max(update.output, num(u.output)), cacheRead: Math.max(update.cacheRead, num(u.cacheRead)), cacheWrite: Math.max(update.cacheWrite, num(u.cacheWrite)), nano: n > update.nano ? n : update.nano };
};
// An assistant message is in several records (message_start, message_update, message_end, the turn_end of its turn and its
// entry of agent_end.messages): of each field the largest counts (draht's json-event.ts serializes each snapshot of it).
// The snapshots must match the turns one to one, or the cost is not known.
const snaps = [];
let runStart = 0;
const readUsage = (u, where) => {
  const num = (v) => (typeof v === "number" && Number.isFinite(v) ? v : 0);
  let nano; try { nano = chargeNano(u?.cost?.total ?? 0); } catch (err) { fail(`an unreadable charge in ${where} (${err.message})`); }
  return { input: num(u?.input), output: num(u?.output), cacheRead: num(u?.cacheRead), cacheWrite: num(u?.cacheWrite), nano };
};
// The id of a response, where draht's provider gave one (AssistantMessage.responseId).
const rid = (m) => (typeof m?.responseId === "string" && m.responseId !== "" ? m.responseId : null);
// One message's records carry one id, and a log has ids on all its assistant records or on none of them: a record that has
// none beside records that do cannot be matched to its message.
let idful = 0, idless = 0, pendingId = null;
const noted = (m) => { if (rid(m) === null) idless++; else idful++; };
// draht starts a message with a provisional snapshot (stopReason "pending", no responseId) before the provider's id is known:
// it takes the id of the completed message that follows and is not a record without one.
const provisional = (m) => rid(m) === null && m?.stopReason === "pending";
const takeId = (m) => {
  if (provisional(m)) return;
  noted(m);
  const id = rid(m);
  if (id !== null && pendingId !== null && pendingId !== id) fail("the records of one assistant message carry different response ids, so they cannot be matched to the turns and the cost of the run is not known");
  if (id !== null) pendingId = id;
};
const maxInto = (a, b) => { for (const k of ["input", "output", "cacheRead", "cacheWrite"]) a[k] = Math.max(a[k], b[k]); if (b.nano > a.nano) a.nano = b.nano; };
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
  if (e.type === "message_start" && e.message?.role === "assistant") {
    // A charge reported for a message that no message_end of its own closed is never dropped: the log is interrupted.
    if (update !== null) fail("a message_update is followed by another assistant message_start before its message_end: the log is interrupted, so the cost of the run is not known");
    assistantStarts++;
    takeId(e.message);
    if (e.message.usage !== null && typeof e.message.usage === "object" && !Array.isArray(e.message.usage)) takeUpdate(e.message.usage);
  }
  if (e.type === "message_update" && e.message !== null && typeof e.message === "object") takeId(e.message);
  if (e.type === "message_update" && e.usage !== null && typeof e.usage === "object" && !Array.isArray(e.usage)) takeUpdate(e.usage);
  if (e.type === "message_end" && e.message?.role === "assistant") {
    if (e.message.stopReason === "pending") fail("an assistant message_end is still pending, so its final charge is unknown");
    const u = e.message.usage ?? {};
    const up = update ?? { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, nano: 0n };
    const snap = { input: Math.max(u.input ?? 0, up.input), output: Math.max(u.output ?? 0, up.output), cacheRead: Math.max(u.cacheRead ?? 0, up.cacheRead), cacheWrite: Math.max(u.cacheWrite ?? 0, up.cacheWrite), nano: up.nano, turn: false, rid: rid(e.message) };
    // No cost field at all counts as 0, as before; a field that is there but not a cost is unknown.
    assistantEnds++;
    takeId(e.message);
    snap.rid = pendingId;
    pendingId = null;
    // draht answers a failed request with a message of zero usage (agent.ts EMPTY_USAGE): the request may have been billed.
    if (e.message.stopReason === "error" || e.message.stopReason === "aborted" || e.message.errorMessage) fail("an assistant turn ended in a failure whose usage draht fills with zeros, so what it cost is not known");
    if (u.cost?.total === undefined) fail("an assistant turn has no charge in its message_end, so what it cost is not known");
    try { const end = chargeNano(u.cost.total); if (end > snap.nano) snap.nano = end; charged++; } catch (err) { fail(`an unreadable charge (${err.message})`); }
    snaps.push(snap);
    update = null;
    r.stopReason = e.message.stopReason ?? r.stopReason;
    if (e.message.errorMessage) r.errorMessage = e.message.errorMessage;
  }
  if (e.type === "turn_end" && e.message?.role === "assistant") {
    const last = snaps[snaps.length - 1];
    if (last === undefined || last.turn) fail("a turn_end carries an assistant message that no message_end of its own came before: the records cannot be matched to the turns, so the cost of the run is not known");
    if (last.rid !== null && rid(e.message) !== null && last.rid !== rid(e.message)) fail("a turn_end carries another response than the message_end before it: the records cannot be matched to the turns, so the cost of the run is not known");
    noted(e.message);
    maxInto(last, readUsage(e.message.usage, "a turn_end")); last.turn = true;
  }
  if (e.type === "agent_end" && Array.isArray(e.messages)) {
    const run = snaps.slice(runStart), listed = e.messages.filter((m) => m?.role === "assistant");
    listed.forEach(noted);
    if (listed.length !== run.length) fail(`agent_end lists ${listed.length} assistant messages for ${run.length} message_end records: they cannot be matched, so the cost of the run is not known`);
    // By response id where there is one, and by position only where there is none; an id twice, or one that no record
    // of the run has, cannot be matched.
    const dup = (ids) => new Set(ids).size !== ids.length;
    if (dup(run.map((x) => x.rid).filter((x) => x !== null)) || dup(listed.map(rid).filter((x) => x !== null))) fail("a response id is given twice in the log, so its records cannot be matched and the cost of the run is not known");
    const claimed = new Set();
    const pairs = listed.map((m, i) => {
      const id = rid(m), at = id === null ? i : run.findIndex((x) => x.rid === id);
      if (at < 0 || claimed.has(at) || (id === null && run[at].rid !== null)) fail("agent_end lists a response that the records of its turns do not match (by id, or by position where it has none), so the cost of the run is not known");
      claimed.add(at);
      return [run[at], readUsage(m.usage, "agent_end")];
    });
    if (pairs.reduce((a, [, x]) => a + x.nano, 0n) > run.reduce((a, x) => a + x.nano, 0n)) fail("agent_end charges more than the records of its turns counted, so the cost of the run is not known");
    for (const [snap, seen] of pairs) maxInto(snap, seen);
    runStart = snaps.length;
  }
  if (e.type === "tool_execution_end") {
    r.toolCalls[e.toolName] = (r.toolCalls[e.toolName] ?? 0) + 1;
    if (e.isError) r.toolErrors++;
    const text = (e.result?.content ?? []).map((c) => c.text ?? "").join("");
    if (e.toolName === "codemode" && (e.isError || text.startsWith("Script failed"))) r.codemodeFailed++;
  }
}
if (idful > 0 && idless > 0) fail("some assistant records carry a response id and others do not, so they cannot be matched to the turns and the cost of the run is not known");
if (update !== null) fail("a message_update has no message_end after it: the log is interrupted, so the cost of the run is not known");
if (records === 0) fail("the log holds no event, so draht ended before it reported anything and the cost of the run is not known");
// A message_end is what a turn is made of: updates alone hold no known cost.
if (assistantEnds === 0) fail("the log holds no assistant turn with its charge in a message_end, so the cost of the run is not known");
if (assistantEnds < r.turns || assistantEnds < assistantStarts || r.turns < turnStarts || agentEnds < agentStarts) fail("the log is interrupted: a turn started or ended without its message_end charge, so the cost of the run is not known");
// A real request always has tokens: a message that reports none (draht's own provider can lose a charge, and answers a failure with zeros) was not metered.
if (snaps.some((x) => x.input === 0 && x.output === 0)) fail("an assistant message reports zero input and zero output tokens, so what it cost is not known");
for (const snap of snaps) { r.input += snap.input; r.output += snap.output; r.cacheRead += snap.cacheRead; r.cacheWrite += snap.cacheWrite; nano += snap.nano; }
r.costNano = String(nano); r.costUsd = Number(formatNano(nano));
console.log(JSON.stringify(r));
