// Local mock of the Anthropic Messages API (SSE) for selftest-ader.sh. No dependencies.
//   node mock-anthropic.mjs <solve|noop> <dir>
// Writes the chosen port to <dir>/port once it listens and appends every request (headers and body) to
// <dir>/requests.jsonl. Request 1 answers with a `codemode` tool call, request 2 with a final text; any further
// request gets a 500 so a looping agent fails the test instead of hanging.
//   solve: the script fixes T1 (src/money.ts: Math.floor back to Math.round) through tools.fs.*
//   noop:  the script changes nothing
// The usage numbers are fixed here and asserted by selftest-ader.sh. Model claude-haiku-5-5 is priced by ader
// (0.10 / 0.50 USD per M, cache write 1.25x, cache read 0.1x), so the cost is exact in micro-dollars:
//   turn 1: 1000*0.10 + 400*0.125 + 40*0.50 = 170   turn 2: 200*0.10 + 2000*0.01 + 10*0.50 = 45   total 0.000215
import { createServer } from "node:http";
import { appendFileSync, writeFileSync } from "node:fs";
const [scenario, dir] = process.argv.slice(2);
const SCRIPTS = {
  solve: `const p = "src/money.ts"; const r = await tools.fs.read({ path: p }); const s = typeof r === "string" ? r : r.text;
const t = s.replace("Math.floor((cents * pct) / 100)", "Math.round((cents * pct) / 100)");
if (t === s) throw new Error("pattern not found"); await tools.fs.write({ path: p, content: t }); return "fixed";`,
  noop: `return "nothing to do";`,
};
if (!SCRIPTS[scenario] || !dir) { console.error("usage: mock-anthropic.mjs <solve|noop> <dir>"); process.exit(2); }
const TURNS = [
  { usage: { input_tokens: 1000, cache_creation_input_tokens: 400, cache_read_input_tokens: 0, output_tokens: 1 }, out: 40 },
  { usage: { input_tokens: 200, cache_creation_input_tokens: 0, cache_read_input_tokens: 2000, output_tokens: 1 }, out: 10 },
];
const sse = (events) => events.map((e) => `event: ${e.type}\ndata: ${JSON.stringify(e)}\n\n`).join("");
const start = (usage) => ({ type: "message_start", message: { id: "msg_mock", type: "message", role: "assistant", model: "claude-haiku-5-5", content: [], usage } });
const stop = (reason, out) => [{ type: "message_delta", delta: { stop_reason: reason }, usage: { output_tokens: out } }, { type: "message_stop" }];
const reply = [
  (t) => sse([start(t.usage),
    { type: "content_block_start", index: 0, content_block: { type: "tool_use", id: "toolu_mock1", name: "codemode", input: {} } },
    { type: "content_block_delta", index: 0, delta: { type: "input_json_delta", partial_json: JSON.stringify({ code: SCRIPTS[scenario] }) } },
    { type: "content_block_stop", index: 0 }, ...stop("tool_use", t.out)]),
  (t) => sse([start(t.usage),
    { type: "content_block_start", index: 0, content_block: { type: "text", text: "" } },
    { type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "Done." } },
    { type: "content_block_stop", index: 0 }, ...stop("end_turn", t.out)]),
];
let n = 0;
const server = createServer((req, res) => {
  const chunks = []; req.on("data", (c) => chunks.push(c));
  req.on("end", () => {
    let body = null; try { body = JSON.parse(Buffer.concat(chunks).toString()); } catch { /* recorded as null */ }
    appendFileSync(`${dir}/requests.jsonl`, JSON.stringify({ url: req.url, headers: req.headers, body }) + "\n");
    if (n >= TURNS.length) { res.writeHead(500, { "content-type": "application/json" }); res.end('{"type":"error","error":{"type":"api_error","message":"mock: no more replies"}}'); return; }
    res.writeHead(200, { "content-type": "text/event-stream" });
    res.end(reply[n](TURNS[n])); n++;
  });
});
server.listen(0, "127.0.0.1", () => writeFileSync(`${dir}/port`, String(server.address().port)));
