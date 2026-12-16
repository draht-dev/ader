// Summarise one ader session log (.ader/sessions/*.jsonl). Usage: node metrics-ader.mjs session.jsonl
// Same JSON shape as metrics.mjs, plus `exit` (ok, error, budget_exceeded, cancelled; "no_summary" when the
// run was killed before ader wrote its last line), `cacheHitRate` and `costKnown`.
// Token definitions match metrics.mjs: `input` is the UNCACHED prompt part only (Anthropic input_tokens,
// which draht's usage.input also is; for OpenAI-compatible providers ader already subtracted the cached part
// from prompt_tokens); cacheRead and cacheWrite are separate and not part of `input`.
// "Prompt tokens" is therefore input + cacheRead + cacheWrite in both. A missing or empty file gives zeros (ader died before
// it logged anything). A file that is not an ader session log fails closed: a line that is not a JSON object with a string
// "type", or a log without a "session" record, is an error, never a known cost of zero: the output is {"metricsError": ...},
// the exit status 1, and run.sh stops the paid runs (BUDGET STOP) instead of adding up nothing.
// Unknown is not 0: a count the provider did not report is null in the session log (OpenAI never reports cache
// writes, a local server may report no usage at all). A field that is null in any turn is null here (input,
// output, cacheRead, cacheWrite), and cacheHitRate is null unless every turn reported input and cacheRead.
// Billed calls that failed (a "failed_call" line: the stream broke or was cut off after usage was reported) are
// summed like the others, but are not turns: the provider charged for them. `calls` counts all billed calls.
// budgetTokens is what ader counted against budget.tokens (the summary line's tokens_used; without a summary the sum
// of the calls' billed_tokens, null when one is unknown): it includes cache writes, and provider totals when the parts
// were missing, so it is the number to compare with the budget. Spike 0 tokens (input + cacheRead + output) stay separate.
// Cost: the sum over the calls that have a cost (ader's price table, else the provider's own figure such as OpenRouter's
// usage.cost). Each call's charge is rounded UP to a nano-dollar and summed as integers (lib/dollars.mjs): costNano (a string)
// is what run.sh's dollar budget adds up, costUsd the same exact amount as a number, never rounded to a display precision.
// costKnown is false when any call has none: then the cost is understated, and run.sh leaves the cost cell empty.
import { existsSync, readFileSync } from "node:fs";
import { chargeNano, formatNano } from "./dollars.mjs";
const r = { turns: 0, calls: 0, budgetTokens: null, input: 0, output: 0, cacheRead: 0, cacheWrite: 0, costUsd: 0, costNano: "0", costKnown: true, toolCalls: {}, toolErrors: 0, codemodeFailed: 0, stopReason: null, errorMessage: null, exit: "no_session", cacheHitRate: null };
const file = process.argv[2];
let unpriced = 0, nano = 0n, summed = 0, summedUnknown = false, summaryTokens = null;
const FIELDS = [["input", "input"], ["output", "output"], ["cacheRead", "cache_read"], ["cacheWrite", "cache_write"]];
const unknown = new Set();
const missingForPrice = new Set();
const fail = (message) => { console.log(JSON.stringify({ metricsError: `${file}: ${message}` })); process.exit(1); };
// Whether a "session" record was read: r.exit cannot say, a summary overwrites it.
let records = 0, sawSession = false, summaryCost = 0, summaries = 0, sessions = 0;
// The first key that an object of `text` (one JSON record) has twice, else null. JSON.parse keeps the last one, so a record with two
// cost fields would be read as one of them and no one could say which.
function repeatedKey(text) {
  const stack = [];
  for (let i = 0; i < text.length; i++) {
    const c = text[i];
    if (c === '"') {
      let j = i + 1;
      while (text[j] !== '"') j += text[j] === "\\" ? 2 : 1;
      let k = j + 1;
      while (k < text.length && " \t\n\r".includes(text[k])) k++; // JSON whitespace: space, tab, LF and CR
      const keys = stack[stack.length - 1];
      if (text[k] === ":" && keys) {
        const key = JSON.parse(text.slice(i, j + 1));
        if (keys.has(key)) return key;
        keys.add(key);
      }
      i = j;
    } else if (c === "{") stack.push(new Set());
    else if (c === "[") stack.push(null);
    else if (c === "}" || c === "]") stack.pop();
  }
  return null;
}
for (const [i, line] of (existsSync(file) ? readFileSync(file, "utf8").split("\n") : []).entries()) {
  if (line.trim() === "") continue;
  let e; try { e = JSON.parse(line); } catch { fail(`line ${i + 1} is not JSON, so the cost of the run cannot be read`); }
  if (e === null || typeof e !== "object" || Array.isArray(e) || typeof e.type !== "string") fail(`line ${i + 1} is not a record with a "type"`);
  records++;
  const again = repeatedKey(line);
  if (again !== null) fail(`line ${i + 1} has the field "${again}" twice, so it cannot be read`);
  if (e.type === "session") { if (++sessions > 1) fail(`line ${i + 1} is a second "session" record`); sawSession = true; r.exit = "no_summary"; }
  if (e.type === "assistant" || e.type === "failed_call") {
    if (e.type === "assistant") r.turns++;
    r.calls++;
    if (typeof e.billed_tokens === "number") summed += e.billed_tokens; else summedUnknown = true;
    const u = e.usage ?? {};
    for (const [key, name] of FIELDS) { if (typeof u[name] === "number") r[key] += u[name]; else unknown.add(key); }
    try { nano += chargeNano(e.cost_usd); } catch {
      unpriced++;
      // Without a cost, say why: a count the price is computed from was missing, or the model has no price.
      for (const [key, name] of FIELDS) if ((key === "input" || key === "output") && typeof u[name] !== "number") missingForPrice.add(key);
    }
    if (e.type === "assistant") r.stopReason = e.stop_reason ?? r.stopReason;
    for (const b of e.blocks ?? []) if (b.type === "tool_use") r.toolCalls[b.name] = (r.toolCalls[b.name] ?? 0) + 1;
  }
  // The script outcome is the tool result; is_error covers failed scripts, refused calls and unknown tools.
  if (e.type === "tool_result" && e.is_error) { r.toolErrors++; r.codemodeFailed++; }
  if (e.type === "summary") { if (++summaries > 1) fail(`line ${i + 1} is a second "summary" record: the log says two things`); r.exit = e.exit ?? r.exit; r.errorMessage = e.error ?? null; if (typeof e.tokens_used === "number") summaryTokens = e.tokens_used; if (typeof e.cost_usd === "number") summaryCost = e.cost_usd; }
}
if (records > 0 && !sawSession) fail(`${records} record(s) but no "session" record: not an ader session log, so the cost of the run cannot be read`);
// A summary that bills something while no call was logged: the log lost its call records, so its cost cannot be read.
if ((summaryCost > 0 || (summaryTokens ?? 0) > 0) && r.calls === 0) fail(`the summary reports a cost of ${summaryCost} and ${summaryTokens ?? 0} tokens but the log holds no model call`);
const prompt = r.input + r.cacheRead + r.cacheWrite;
r.cacheHitRate = prompt > 0 && !unknown.has("input") && !unknown.has("cacheRead") ? Math.round((r.cacheRead / prompt) * 1e4) / 1e4 : null;
for (const key of unknown) r[key] = null;
r.costNano = String(nano); r.costUsd = Number(formatNano(nano));
r.costKnown = unpriced === 0;
r.costUnknownWhy = unpriced === 0 ? null : missingForPrice.size > 0 ? `a count its price needs was not reported (${[...missingForPrice].join(", ")})` : "the model is not in ader's price table and the provider reported no cost";
r.budgetTokens = summaryTokens ?? (r.calls > 0 && !summedUnknown ? summed : r.calls === 0 ? 0 : null);
// An unpriced turn counts as $0 in costUsd and would silently defeat run.sh's dollar budget stop; ADER_TOKENS still applies.
if (unpriced) console.error(`metrics-ader: ${unpriced} turn(s) without a cost (${r.costUnknownWhy}), cost is understated and the dollar budget cannot stop this run`);
if ([...unknown].some((k) => k !== "cacheWrite")) console.error(`metrics-ader: not reported by the provider: ${[...unknown].join(", ")} (null, not 0)`);
console.log(JSON.stringify(r));
