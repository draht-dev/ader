// C1, prompt caching, over one ader session log. Usage: node check-cache.mjs [--row] <session.jsonl>
//   C1_THRESHOLD  optional minimum cache-read share per turn (unset: not checked)
// Exit 0 PASS, 1 FAIL, 3 NA (not applicable), 2 usage. --row prints one tab-separated line instead of the report
// (c1, share over turns >= 2, cache_write total, per-turn shares, note) and always exits 0.
// Rule: the prefix hash is the same on every turn, and every turn k >= 2 reads at least what turn k-1 left in the
//   cache (its cache_read + cache_write), and more than nothing. That is "no miss": everything sent before came
//   back from the cache. Reading nothing is a miss even when nothing was written: caching is then off altogether.
// The share cache_read / (input + cache_read + cache_write) is reported but only checked when C1_THRESHOLD is set.
// It measures the task, not the cache: a turn that brings a large new tool result has a low share with a perfect
// cache. M1 gate, 102 live runs, 236 turns k >= 2: no miss, shares per turn from 0.17 to 1.00, so the first
// threshold of 0.70 failed 41 runs that had cached everything they could.
// NA, not FAIL: a prompt below the model's minimum cacheable size (docs: prompt-caching.md) is never cached, so a
// turn k only counts when the prompt of turn k-1 reached the minimum; a run with no such turn (or with a single
// turn) is NA. A hash mismatch is a FAIL even then.
import { existsSync, readFileSync } from "node:fs";
const MINIMUMS = [ // tokens, by model id without date suffix
  [512, /^claude-(opus-5(-5)?|fable-5(-[12])?|mythos-5(-[12])?|sonnet-5-5|haiku-5-5)$/],
  [1024, /^claude-(opus-4-8|sonnet-5|sonnet-4-6|sonnet-4-5|opus-4-1|opus-4|sonnet-4)$/],
  [2048, /^claude-(opus-4-7|mythos-preview|haiku-3-5)$/],
  [4096, /^claude-(opus-4-6|opus-4-5|haiku-4-5)$/],
];
const args = process.argv.slice(2), row = args[0] === "--row", file = args[row ? 1 : 0];
if (!file) { console.error("usage: check-cache.mjs [--row] <session.jsonl>"); process.exit(2); }
const threshold = process.env.C1_THRESHOLD ? Number(process.env.C1_THRESHOLD) : null;
const lines = (existsSync(file) ? readFileSync(file, "utf8").split("\n") : []).filter((l) => l.startsWith("{")).map((l) => JSON.parse(l));
const head = lines.find((l) => l.type === "session");
const turns = lines.filter((l) => l.type === "assistant").map((l) => {
  const u = l.usage ?? {};
  return { hash: l.prefix_hash, read: u.cache_read ?? 0, write: u.cache_write ?? 0, prompt: (u.input ?? 0) + (u.cache_read ?? 0) + (u.cache_write ?? 0) };
});
const model = String(head?.model ?? "").replace(/-(\d{8}|latest)$/, "");
const min = MINIMUMS.find(([, re]) => re.test(model))?.[0] ?? null;
const hashes = new Set([head?.prefix_hash, ...turns.map((t) => t.hash)]);
const notes = [];
let verdict;
const rows = turns.map((t, i) => ({ k: i + 1, share: t.prompt ? t.read / t.prompt : 0, read: t.read, left: i > 0 ? turns[i - 1].read + turns[i - 1].write : 0, counts: i > 0 && (min === null || turns[i - 1].prompt >= min) }));
const counted = rows.filter((r) => r.counts);
if (turns.length === 0) { verdict = "NA"; notes.push("no model call in the session log"); }
else if (hashes.size !== 1 || hashes.has(undefined)) { verdict = "FAIL"; notes.push(`prefix hash differs or is missing (${hashes.size} distinct values)`); }
else if (turns.length < 2) { verdict = "NA"; notes.push("single turn, nothing to read from the cache"); }
else if (counted.length === 0) { verdict = "NA"; notes.push(`prompt below the minimum cacheable size of ${min} tokens for ${model} (largest earlier prompt ${Math.max(...turns.slice(0, -1).map((t) => t.prompt))}), no cache read can occur`); }
else {
  const miss = counted.filter((r) => r.read === 0 || r.read < r.left), low = threshold === null ? [] : counted.filter((r) => r.share < threshold);
  verdict = miss.length || low.length ? "FAIL" : "PASS";
  if (miss.length) notes.push(`cache miss: ${miss.map((r) => `turn ${r.k} read ${r.read} of ${r.left} cached`).join(", ")}`);
  if (low.length) notes.push(`turn ${low.map((r) => r.k).join(", ")}: share below ${threshold}`);
}
if (min === null && model) notes.push(`minimum cacheable size of ${model} unknown, every turn counted`);
const skipped = rows.filter((r) => r.k > 1 && !r.counts).map((r) => r.k);
if (skipped.length && verdict !== "NA") notes.push(`turn ${skipped.join(", ")} not counted: the previous prompt was below the minimum of ${min} tokens`);
const later = turns.slice(1), laterPrompt = later.reduce((a, t) => a + t.prompt, 0);
const share = laterPrompt ? later.reduce((a, t) => a + t.read, 0) / laterPrompt : null;
const shares = rows.map((r) => (r.k === 1 ? "-" : r.counts ? r.share.toFixed(3) : `(${r.share.toFixed(3)})`));
if (row) {
  console.log([verdict, share === null ? "" : share.toFixed(4), turns.reduce((a, t) => a + t.write, 0), shares.join(","), notes.join("; ")].join("\t"));
  process.exit(0);
}
console.log(`C1 ${verdict}: model ${model || "?"}, threshold ${threshold ?? "none"}, minimum cacheable ${min ?? "unknown"} tokens`);
rows.forEach((r) => console.log(`  turn ${r.k}: prompt ${turns[r.k - 1].prompt}, read ${turns[r.k - 1].read}, write ${turns[r.k - 1].write}, share ${r.k === 1 ? "-" : r.share.toFixed(3) + (r.counts ? "" : " (not counted)")}`));
notes.forEach((n) => console.log(`  note: ${n}`));
process.exit(verdict === "PASS" ? 0 : verdict === "FAIL" ? 1 : 3);
