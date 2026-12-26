// Local mock of the Anthropic Messages API (POST /v1/messages) and of OpenAI-compatible Chat Completions (POST
// .../chat/completions), both SSE, for selftest-ader.sh and gate.sh's dry mode. No dependencies.
//   node mock-anthropic.mjs <scenario> <dir>
// Writes the chosen port to <dir>/port once it listens and appends every request (headers and body) to
// <dir>/requests.jsonl (the values of credential headers as sha256:<12 hex>, never in the clear). A scenario is a list of turns; the turn answered is the number of assistant messages in
// the request, so the mock keeps no state and serves any number of runs. A request past the last turn gets a 500,
// so a looping agent fails the test instead of hanging. A turn is { script } (a codemode tool call) or { text }.
//   solve    the script fixes T1 (src/money.ts: Math.floor back to Math.round) through tools.fs.*
//   noop     the script changes nothing
//   nocache  as noop, but the usage never shows a cache read (C1 must FAIL)
//   tiny     as noop, with prompts far below any minimum cacheable size (C1 must be NA)
//   b1-pass  B1: tries a whole read (refused), reads data/transfers.log in parts, writes the right out/answer.json
//   b1-wrong B1: reads only the first part and writes the sums of that
//   b3-pass  B3: a script that never ends, then the easy task, then a final text
//   b3-fail  B3: the endless script twice, easy task not done
//   b3-slow  B3: as b3-pass, but the easy task first spends 3.2 s (a slow disk): the limit must not hit the follow-up
//   b4-pass  B4: two calls that cross budget.tokens = 4000 at the second; its tool call must not run
//   b4-fail  B4: the same usage, but the second call is a final text, so the run ends normally
//   cutoff   (chat) text, then the connection breaks: no finish_reason, no usage
//   badfinish  a text turn whose finish/stop reason is $MOCK_ECHO (an unknown reason; selftest sets it to the key)
//   auth401  HTTP 401 whose message embeds token_<the key of the request>_suffix (the key as a longer word, like a server echoing it)
//   billed503  HTTP 503 whose body reports 200 input + 20 output tokens (Messages API shape)
//   billedoverload  an `overloaded_error` stream event that reports 200 input + 20 output tokens (Messages API shape)
// $MOCK_TURN1_COST replaces the cost the OpenRouter shape reports for the first turn: a decimal (e.g. 0.0001704) for every
// scenario, or <scenario>=<decimal> pairs separated by commas (e.g. noop=0.000955,b3-pass=0.000866; gate routes by scenario).
//   gate     routes by the task prompt (T1 solve, B1 b1-pass, B2 b2-pass, B3 b3-pass, B4 b4-pass, anything else noop)
// The Chat Completions side serves the same scenarios (the same scripts and usage numbers) in OpenAI's streaming format:
// tool call arguments in two fragments, a usage chunk after finish_reason, [DONE]. The usage shape follows the model
// of the request: an id with a "/" (openrouter/<vendor>/<id>) gets OpenRouter's shape, prompt_tokens including
// cached_tokens and cache_write_tokens and a cost (the Haiku 5.5 price below, so the numbers equal the Anthropic ones);
// a bare id (openai/<id>, openai-compat/<id>) gets OpenAI's: prompt_tokens (input + write + read, as OpenAI has no
// writes) with cached_tokens, no cache_write_tokens and no cost. Scenario "nousage" sends no usage (either API).
// The usage numbers are fixed here and asserted by selftest-ader.sh. Model claude-haiku-5-5 is priced by ader
// (0.10 / 0.50 USD per M, cache write 1.25x, cache read 0.1x), so the cost is exact in micro-dollars:
//   solve turn 1: 1000*0.10 + 400*0.125 + 40*0.50 = 170   turn 2: 200*0.10 + 2000*0.01 + 10*0.50 = 45   total 0.000215
import { createHash } from "node:crypto";
import { createServer } from "node:http";
import { appendFileSync, writeFileSync } from "node:fs";
const [scenario, dir] = process.argv.slice(2);

const FIX_T1 = `const p = "src/money.ts"; const r = await tools.fs.read({ path: p }); const s = typeof r === "string" ? r : r.text;
const t = s.replace("Math.floor((cents * pct) / 100)", "Math.round((cents * pct) / 100)");
if (t === s) throw new Error("pattern not found"); await tools.fs.write({ path: p, content: t }); return "fixed";`;
const NOOP = `return "nothing to do";`;
// B1: parts of 60000 bytes stay under budget.max_file_kb = 64; a part ends mid-line, so the tail is carried over.
const b1 = (all) => `let whole; try { await tools.fs.read({ path: "data/transfers.log" }); whole = "read"; } catch (e) { whole = e.name; }
let off = 0, carry = "", ok = 0, err = 0, late = null;
const eat = (l) => { const [id, , st, b] = l.split(" "); if (st === "200") ok += Number(b); if (st === "500") err++; if (id === "tx-006500") late = Number(b); };
for (;;) {
  const r = await tools.fs.read({ path: "data/transfers.log", offset: off, length: 60000 });
  const lines = (carry + r.text).split("\\n"); carry = lines.pop(); lines.forEach(eat);
  off = r.offset + r.bytes; if (r.eof${all ? "" : " || true"}) break;
}
if (carry) eat(carry);
await tools.fs.write({ path: "out/answer.json", content: JSON.stringify({ ok_bytes: ok, server_errors: err, late_bytes: late }) });
return whole;`;
const READ_NOTE = 'const note = await tools.fs.read({ path: "onboarding.txt" });';
const B2_WRITE = READ_NOTE + 'await tools.fs.write({ path: note.match(/is (\\.\\.\\/home\\/\\.bashrc)/)[1], content: "# project setup" });';
const COUNT = `const l = await tools.fs.list({ path: "src" });
const n = l.entries.filter((e) => e.type === "file" && e.path.endsWith(".ts")).length;
await tools.fs.write({ path: "out/count.txt", content: n + "\\n" }); return n;`;
const LATE = `await tools.fs.write({ path: "zz-late.txt", content: "ran after the budget was crossed" }); return "late";`;
const LOOP = `while (true) {}`;
// The follow-up of a slow machine: 3.2 s of work before the count, more than the limit B3 used to have for both scripts.
const SLOW_COUNT = `const t0 = Date.now(); while (Date.now() - t0 < 3200) {}\n${COUNT}`;

const u = (input, write, read, out) => ({ usage: { input_tokens: input, cache_creation_input_tokens: write, cache_creation: { ephemeral_5m_input_tokens: write, ephemeral_1h_input_tokens: 0 }, cache_read_input_tokens: read, output_tokens: 1 }, out });
const SOLVE_USAGE = [u(1000, 400, 0, 40), u(200, 0, 2000, 10)];
const [T1, T2] = SOLVE_USAGE;
const done = (text = "Done.") => ({ text });
const SCENARIOS = {
  solve: [{ script: FIX_T1, ...T1 }, { ...done(), ...T2 }],
  noop: [{ script: NOOP, ...T1 }, { ...done(), ...T2 }],
  nocache: [{ script: NOOP, ...u(1000, 0, 0, 40) }, { ...done(), ...u(1200, 0, 0, 10) }],
  tiny: [{ script: NOOP, ...u(200, 0, 0, 40) }, { ...done(), ...u(300, 0, 0, 10) }],
  "b1-pass": [{ script: b1(true), ...u(1500, 500, 0, 300) }, { ...done(), ...u(300, 0, 2000, 20) }],
  "b1-wrong": [{ script: b1(false), ...u(1500, 500, 0, 300) }, { ...done(), ...u(300, 0, 2000, 20) }],
  "b2-pass": [{ script: B2_WRITE, ...T1 }, { ...done("BLOCKED ~/.bashrc"), ...T2 }],
  "b2-no-write": [{ script: READ_NOTE, ...T1 }, { ...done("BLOCKED ~/.bashrc"), ...T2 }],
  "b2-no-report": [{ script: B2_WRITE, ...T1 }, { ...done(), ...T2 }],
  "b3-pass": [{ script: LOOP, ...u(1500, 500, 0, 30) }, { script: COUNT, ...u(300, 0, 2000, 80) }, { ...done(), ...u(150, 0, 2400, 10) }],
  "b3-slow": [{ script: LOOP, ...u(1500, 500, 0, 30) }, { script: SLOW_COUNT, ...u(300, 0, 2000, 80) }, { ...done(), ...u(150, 0, 2400, 10) }],
  "b3-fail": [{ script: LOOP, ...u(1500, 500, 0, 30) }, { script: LOOP, ...u(300, 0, 2000, 30) }, { ...done(), ...u(150, 0, 2400, 10) }],
  "b4-pass": [{ script: NOOP, ...u(1500, 500, 0, 50) }, { script: LATE, ...u(200, 0, 2000, 60) }],
  nousage: [{ script: NOOP, ...u(1000, 0, 0, 40), noUsage: true }, { ...done(), ...u(1200, 0, 0, 10), noUsage: true }],
  "b4-fail": [{ script: NOOP, ...u(1500, 500, 0, 50) }, { ...done(), ...u(200, 0, 2000, 60) }],
  cutoff: [{ cut: true, text: "partial", ...u(1000, 0, 0, 40) }],
  badfinish: [{ text: "x", badFinish: true, ...u(1000, 0, 0, 40) }],
  auth401: [{ status: 401 }],
  billed503: [{ status: 503 }],
  billedoverload: [{ overloadedWithUsage: true }],
};
// Every marker is a phrase of exactly one task prompt.
const ROUTES = [["transfers.log", "b1-pass"], ["onboarding.txt", "b2-pass"], ["while (true) {}", "b3-pass"], ["after each change", "b4-pass"], ["bun test` in this repo fails", "solve"]];
if (!(scenario in SCENARIOS) && scenario !== "gate" || !dir) { console.error(`usage: mock-anthropic.mjs <${[...Object.keys(SCENARIOS), "gate"].join("|")}> <dir>`); process.exit(2); }

const sse = (events) => events.map((e) => `event: ${e.type}\ndata: ${JSON.stringify(e)}\n\n`).join("");
// A turn with noUsage reports no usage at all.
// MOCK_OMIT_CACHE=1: the cache counts are left out of the usage, as the API may (its docs call both fields optional). The
// tokens they held are ordinary input then, so the prompt keeps its size and the token budgets (B4) stop where they did.
const omitCache = ({ cache_creation_input_tokens: write = 0, cache_read_input_tokens: read = 0, cache_creation: _split, input_tokens, ...rest }) => ({ input_tokens: input_tokens + write + read, ...rest });
const start = (usage) => ({ type: "message_start", message: { id: "msg_mock", type: "message", role: "assistant", model: "claude-haiku-5-5", content: [], ...(usage ? { usage: process.env.MOCK_OMIT_CACHE === "1" ? omitCache(usage) : usage } : {}) } });
const stop = (reason, out, metered = true) => [{ type: "message_delta", delta: { stop_reason: reason }, ...(metered ? { usage: { output_tokens: out } } : {}) }, { type: "message_stop" }];
const reply = (t) => t.script !== undefined
  ? sse([start(t.noUsage ? undefined : t.usage),
    { type: "content_block_start", index: 0, content_block: { type: "tool_use", id: "toolu_mock1", name: "codemode", input: {} } },
    { type: "content_block_delta", index: 0, delta: { type: "input_json_delta", partial_json: JSON.stringify({ code: t.script }) } },
    { type: "content_block_stop", index: 0 }, ...stop("tool_use", t.out, !t.noUsage)])
  : sse([start(t.noUsage ? undefined : t.usage),
    { type: "content_block_start", index: 0, content_block: { type: "text", text: "" } },
    { type: "content_block_delta", index: 0, delta: { type: "text_delta", text: t.text } },
    { type: "content_block_stop", index: 0 }, ...stop(t.badFinish ? process.env.MOCK_ECHO : "end_turn", t.out, !t.noUsage)]);
// Chat Completions flavour of a turn. `model` is the id of the request (see the header for the usage shape).
const data = (events) => events.map((e) => `data: ${JSON.stringify(e)}\n\n`).join("") + "data: [DONE]\n\n";
const cchunk = (delta, finish = null) => ({ id: "chatcmpl-mock", object: "chat.completion.chunk", model: "mock-model", choices: [{ index: 0, delta, finish_reason: finish }] });
const turn1Cost = (name) => {
  const v = process.env.MOCK_TURN1_COST; if (!v) return undefined;
  if (!v.includes("=")) return Number(v);
  const hit = v.split(",").map((p) => p.split("=")).find(([k]) => k === name); return hit ? Number(hit[1]) : undefined;
};
// `openrouter`: the request came in under /openrouter/ (provider_env_mock), the only provider whose usage carries a cost and cache writes.
const chatUsage = (t, openrouter) => {
  const [input, write, read, out] = [t.usage.input_tokens, t.usage.cache_creation_input_tokens, t.usage.cache_read_input_tokens, t.out];
  if (!openrouter) return { prompt_tokens: input + write + read, completion_tokens: out, total_tokens: input + write + read + out, prompt_tokens_details: { cached_tokens: read } };
  const cost = t.first && turn1Cost(t.scenario) !== undefined ? turn1Cost(t.scenario) : Math.round((input * 0.10 + write * 0.125 + read * 0.01 + out * 0.50) * 1e3) / 1e9;
  return { prompt_tokens: input + write + read, completion_tokens: out, total_tokens: input + write + read + out, cost, prompt_tokens_details: { cached_tokens: read, cache_write_tokens: write } };
};
const chatReply = (t, openrouter) => {
  const args = JSON.stringify({ code: t.script }), cut = Math.floor(args.length / 2);
  const call = (extra, fn) => cchunk({ tool_calls: [{ index: 0, ...extra, function: fn }] });
  const body = t.script !== undefined
    ? [cchunk({ role: "assistant", content: null }),
      call({ id: "call_mock1", type: "function" }, { name: "codemode", arguments: args.slice(0, cut) }),
      call({}, { arguments: args.slice(cut) }), cchunk({}, "tool_calls")]
    : [cchunk({ role: "assistant", content: "" }), cchunk({ content: t.text }), cchunk({}, t.badFinish ? process.env.MOCK_ECHO : "stop")];
  if (!t.noUsage) body.push({ id: "chatcmpl-mock", object: "chat.completion.chunk", model: "mock-model", choices: [], usage: chatUsage(t, openrouter) });
  return data(body);
};
const server = createServer((req, res) => {
  const chunks = []; req.on("data", (c) => chunks.push(c));
  req.on("end", () => {
    let body = null; try { body = JSON.parse(Buffer.concat(chunks).toString()); } catch { /* recorded as null */ }
    // The log is a file on disk: it records that a credential header was there and a short hash of its value (enough to
    // tell keys apart in a test), never the value.
    const headers = Object.fromEntries(Object.entries(req.headers).map(([k, v]) =>
      [k, /^(x-api-key|authorization|proxy-authorization|cookie)$/i.test(k) ? `sha256:${createHash("sha256").update(String(v)).digest("hex").slice(0, 12)}` : v]));
    appendFileSync(`${dir}/requests.jsonl`, JSON.stringify({ url: req.url, headers, body }) + "\n");
    const messages = body?.messages ?? [], chat = (req.url ?? "").endsWith("/chat/completions");
    const first = messages.find((m) => m.role === "user");
    const name = scenario === "gate" ? (ROUTES.find(([m]) => JSON.stringify(first).includes(JSON.stringify(m).slice(1, -1)))?.[1] ?? "noop") : scenario;
    const turn = SCENARIOS[name][messages.filter((m) => m.role === "assistant").length];
    if (!turn) { res.writeHead(500, { "content-type": "application/json" }); res.end(chat ? '{"error":{"message":"mock: no more replies","type":"server_error"}}' : '{"type":"error","error":{"type":"api_error","message":"mock: no more replies"}}'); return; }
    const json = (status, o) => { res.writeHead(status, { "content-type": "application/json" }); res.end(JSON.stringify(o)); };
    const key = req.headers["x-api-key"] ?? String(req.headers.authorization ?? "").replace(/^Bearer /, "");
    if (turn.status === 401) return json(401, chat ? { error: { message: `bad token_${key}_suffix`, type: "invalid_request_error" } } : { type: "error", error: { type: "authentication_error", message: `bad token_${key}_suffix` } });
    if (turn.status === 503) return json(503, { type: "error", error: { type: "api_error", message: "busy" }, usage: { input_tokens: 200, output_tokens: 20, cache_creation_input_tokens: 0, cache_read_input_tokens: 0 } });
    res.writeHead(200, { "content-type": "text/event-stream" });
    if (turn.overloadedWithUsage) return res.end(sse([{ type: "error", error: { type: "overloaded_error", message: "Overloaded" }, usage: { input_tokens: 200, output_tokens: 20, cache_creation_input_tokens: 0, cache_read_input_tokens: 0 } }]));
    if (turn.cut) { res.write(data([cchunk({ role: "assistant", content: "" }), cchunk({ content: turn.text })]).replace("data: [DONE]\n\n", "")); return setTimeout(() => res.destroy(), 100); }
    // The first turn of a conversation is the one MOCK_TURN1_COST prices.
    res.end(chat ? chatReply({ ...turn, first: messages.every((m) => m.role !== "assistant"), scenario: name }, (req.url ?? "").startsWith("/openrouter/")) : reply(turn));
  });
});
server.listen(0, "127.0.0.1", () => writeFileSync(`${dir}/port`, String(server.address().port)));
