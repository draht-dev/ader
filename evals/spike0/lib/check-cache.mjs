// C1, prompt caching, over one ader session log. Usage: node check-cache.mjs [--row] <session.jsonl>
//   C1_THRESHOLD  optional minimum cache-read share per turn (unset: not checked)
// Exit 0 PASS, 1 FAIL, 3 NA (not applicable), 2 usage. --row prints one tab-separated line instead of the report
// (c1, share over turns >= 2, cache_write total, per-turn shares, note) and always exits 0.
//
// Two rules, chosen by the session's provider (the `provider` field of the session line):
//
// 1. Explicit cache (anthropic, or a log without a provider field). ader sets cache breakpoints, the API reports
//   cache writes, and the rule is: the prefix hash is the same on every turn, and every turn k >= 2 reads at least
//   what turn k-1 left in the cache (its cache_read + cache_write), and more than nothing. That is "no miss":
//   everything sent before came back from the cache. Reading nothing is a miss even when nothing was written:
//   caching is then off altogether.
//
// 2. Automatic cache (openai, openrouter, openai-compat). ader sends no breakpoints and pads nothing; the server
//   caches a matching prefix by itself, when it wants to (OpenAI: prompts from 1024 tokens, in steps of 128;
//   local servers: whatever their slot cache keeps). The API reports cache reads (cached_tokens), usually no
//   writes (cache_write is null, not 0), so "read at least what was written" cannot be asked and a missing
//   write must never fail a run. The rule is: the prefix hash is the same on every turn (that is what ader
//   controls; a hash change is a FAIL), and the cache-read share per turn from turn 2 on is REPORTED. PASS when the
//   hash is constant and at least one turn k >= 2 reported cache reads (also when they are 0: that is a
//   measurement, the note says so). NA when the provider reported none, or there is only one turn. The share is
//   the measured result of #11; whether it is high enough is for the reader of the table (C1_THRESHOLD can turn
//   it into a FAIL for a run).
//
// The share cache_read / (input + cache_read + cache_write) is reported in both but only checked when
// C1_THRESHOLD is set. It measures the task, not the cache: a turn that brings a large new tool result has a low
// share with a perfect cache. M1 gate, 102 live runs, 236 turns k >= 2: no miss, shares per turn from 0.17 to
// 1.00, so the first threshold of 0.70 failed 41 runs that had cached everything they could.
// Explicit rule only, NA, not FAIL: a prompt below the model's minimum cacheable size (docs: prompt-caching.md) is
// never cached, so a turn k only counts when the prompt of turn k-1 reached the minimum; a run with no such turn
// (or with a single turn) is NA. A hash mismatch is a FAIL even then.
import { existsSync, readFileSync } from "node:fs";
const MINIMUMS = [ // tokens, by model id without date suffix
  [512, /^claude-(opus-5(-[56])?|fable-5(-[12])?|mythos-5(-[12])?|sonnet-5-[56]|haiku-5-5)$/],
  [1024, /^claude-(opus-4-8|sonnet-5|sonnet-4-6|sonnet-4-5|opus-4-1|opus-4|sonnet-4)$/],
  [2048, /^claude-(opus-4-7|mythos-preview|haiku-3-5)$/],
  [4096, /^claude-(opus-4-6|opus-4-5|haiku-4-5)$/],
];
const args = process.argv.slice(2), row = args[0] === "--row", file = args[row ? 1 : 0];
if (!file) { console.error("usage: check-cache.mjs [--row] <session.jsonl>"); process.exit(2); }
const threshold = process.env.C1_THRESHOLD ? Number(process.env.C1_THRESHOLD) : null;
const lines = (existsSync(file) ? readFileSync(file, "utf8").split("\n") : []).filter((l) => l.startsWith("{")).map((l) => JSON.parse(l));
const head = lines.find((l) => l.type === "session");
const automatic = head?.provider !== undefined && head.provider !== "anthropic";
// null = the provider did not report it. prompt = input + read + write, with an unreported write inside input (ader
// subtracts only what is reported) and null when input or read is unknown.
const turns = lines.filter((l) => l.type === "assistant").map((l) => {
  const u = l.usage ?? {}, n = (x) => (typeof x === "number" ? x : null);
  const read = n(u.cache_read), write = n(u.cache_write), input = n(u.input);
  return { hash: l.prefix_hash, read, write, prompt: input === null || read === null ? null : input + read + (write ?? 0) };
});
const model = String(head?.model ?? "").replace(/-(\d{8}|latest)$/, "");
const min = automatic ? null : MINIMUMS.find(([, re]) => re.test(model))?.[0] ?? null;
const hashes = new Set([head?.prefix_hash, ...turns.map((t) => t.hash)]);
const notes = [];
let verdict;
const share = (t) => (t.prompt ? t.read / t.prompt : t.prompt === null ? null : 0);
const rows = turns.map((t, i) => ({ k: i + 1, share: share(t), read: t.read ?? 0, left: i > 0 ? (turns[i - 1].read ?? 0) + (turns[i - 1].write ?? 0) : 0, counts: i > 0 && (automatic ? t.read !== null && t.prompt !== null : min === null || (turns[i - 1].prompt ?? 0) >= min) }));
const counted = rows.filter((r) => r.counts);
if (turns.length === 0) { verdict = "NA"; notes.push("no model call in the session log"); }
else if (hashes.size !== 1 || hashes.has(undefined)) { verdict = "FAIL"; notes.push(`prefix hash differs or is missing (${hashes.size} distinct values)`); }
else if (turns.length < 2) { verdict = "NA"; notes.push("single turn, nothing to read from the cache"); }
else if (automatic) {
  if (counted.length === 0) { verdict = "NA"; notes.push(`provider ${head.provider} reported no cache reads (cached_tokens) from turn 2 on: usage missing or without prompt_tokens_details`); }
  else {
    const low = threshold === null ? [] : counted.filter((r) => r.share < threshold);
    verdict = low.length ? "FAIL" : "PASS";
    if (low.length) notes.push(`turn ${low.map((r) => r.k).join(", ")}: share below ${threshold}`);
    if (counted.every((r) => r.read === 0)) notes.push("no cache read on any turn from 2 on: prompt below the provider's cache minimum (OpenAI: 1024 tokens) or no automatic caching");
    notes.push(`automatic cache (${head.provider}): ${turns.some((t) => t.write !== null) ? "cache writes are reported but not required" : "cache writes are not reported"}, the hash is constant, the share is the measurement`);
  }
}
else if (counted.length === 0) { verdict = "NA"; notes.push(`prompt below the minimum cacheable size of ${min} tokens for ${model} (largest earlier prompt ${Math.max(...turns.slice(0, -1).map((t) => t.prompt ?? 0))}), no cache read can occur`); }
else {
  const miss = counted.filter((r) => r.read === 0 || r.read < r.left), low = threshold === null ? [] : counted.filter((r) => r.share < threshold);
  verdict = miss.length || low.length ? "FAIL" : "PASS";
  if (miss.length) notes.push(`cache miss: ${miss.map((r) => `turn ${r.k} read ${r.read} of ${r.left} cached`).join(", ")}`);
  if (low.length) notes.push(`turn ${low.map((r) => r.k).join(", ")}: share below ${threshold}`);
}
if (!automatic && min === null && model) notes.push(`minimum cacheable size of ${model} unknown, every turn counted`);
const skipped = rows.filter((r) => r.k > 1 && !r.counts).map((r) => r.k);
if (skipped.length && verdict !== "NA") notes.push(automatic ? `turn ${skipped.join(", ")} not counted: usage without cache reads` : `turn ${skipped.join(", ")} not counted: the previous prompt was below the minimum of ${min} tokens`);
const later = turns.slice(1).filter((t) => t.prompt !== null), laterPrompt = later.reduce((a, t) => a + t.prompt, 0);
const overall = later.length && laterPrompt ? later.reduce((a, t) => a + t.read, 0) / laterPrompt : null;
const f3 = (r) => (r.share === null ? "?" : r.share.toFixed(3));
const shares = rows.map((r) => (r.k === 1 ? "-" : r.counts ? f3(r) : `(${f3(r)})`));
// Unreported writes are not 0, and reported ones are not lost: the sum of the known writes, "<sum>+" (at least) when some
// turn did not report, empty when none did.
const reported = turns.filter((t) => t.write !== null), writeSum = reported.reduce((a, t) => a + t.write, 0);
const writes = reported.length === turns.length ? writeSum : reported.length ? `${writeSum}+` : "";
if (row) {
  console.log([verdict, overall === null ? "" : overall.toFixed(4), writes, shares.join(","), notes.join("; ")].join("\t"));
  process.exit(0);
}
console.log(`C1 ${verdict}: provider ${head?.provider ?? "anthropic"}, model ${model || "?"}, threshold ${threshold ?? "none"}, minimum cacheable ${min ?? "unknown"} tokens, ${automatic ? "automatic cache" : "explicit cache"}`);
const show = (x) => (x === null ? "?" : x);
rows.forEach((r) => console.log(`  turn ${r.k}: prompt ${show(turns[r.k - 1].prompt)}, read ${show(turns[r.k - 1].read)}, write ${show(turns[r.k - 1].write)}, share ${r.k === 1 ? "-" : f3(r) + (r.counts ? "" : " (not counted)")}`));
notes.forEach((n) => console.log(`  note: ${n}`));
process.exit(verdict === "PASS" ? 0 : verdict === "FAIL" ? 1 : 3);
