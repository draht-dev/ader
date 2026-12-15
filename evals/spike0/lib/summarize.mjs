// Aggregate results.tsv files: node summarize.mjs results/<run>/results.tsv [...]
// Uses results.tsv.rescored (from rescore.sh) when present. "pass" is strict; "answer ok" also counts SCRATCH
// (correct answer, but new scratch files left in the tree).
import { existsSync, readFileSync } from "node:fs";
const rows = [];
for (const f of process.argv.slice(2)) {
  const model = (readFileSync(f.replace(/results\.tsv$/, "meta.txt"), "utf8").match(/model=(\S+)/) ?? [])[1] ?? "?";
  const src = existsSync(f + ".rescored") ? f + ".rescored" : f;
  const [head, ...lines] = readFileSync(src, "utf8").replace(/\n+$/, "").split("\n");
  const cols = head.split("\t");
  for (const l of lines) {
    const v = l.split("\t"); if (v.length < cols.length) continue;
    const r = Object.fromEntries(cols.map((c, i) => [c, v[i]])); r.model = model; r.src = f; rows.push(r);
  }
}
const num = (x) => Number(x) || 0;
const med = (xs) => { const s = [...xs].sort((a, b) => a - b); return s.length ? (s.length % 2 ? s[(s.length - 1) / 2] : (s[s.length / 2 - 1] + s[s.length / 2]) / 2) : 0; };
const group = (keyf) => { const m = new Map(); for (const r of rows) { const k = keyf(r); if (!m.has(k)) m.set(k, []); m.get(k).push(r); } return m; };
const line = (k, rs) => {
  const pass = rs.filter((r) => r.pass === "PASS").length;
  // An empty cell is a count or cost the provider did not report: unknown ("-"), never 0.
  const all = (cols) => rs.every((r) => cols.every((c) => /^\d+$/.test(r[c])));
  const tok = rs.map((r) => num(r.input) + num(r.cache_read) + num(r.output));
  const costs = rs.every((r) => /^[\d.e-]+$/.test(r.cost_usd)) ? rs.reduce((a, r) => a + num(r.cost_usd), 0).toFixed(4) : "-";
  const ans = rs.filter((r) => r.pass === "PASS" || r.pass === "SCRATCH").length;
  return `| ${k} | ${pass}/${rs.length} | ${ans}/${rs.length} | ${med(rs.map((r) => num(r.wall_s))).toFixed(1)} | ${med(rs.map((r) => num(r.turns)))} | ${all(["input", "cache_read", "output"]) ? Math.round(med(tok)) : "-"} | ${all(["output"]) ? Math.round(med(rs.map((r) => num(r.output)))) : "-"} | ${costs} | ${rs.reduce((a, r) => a + num(r.codemode_failed), 0)} |`;
};
const H = "| | pass | answer ok | wall s (median) | turns (median) | tokens in+cache+out (median) | output tokens (median) | cost USD (sum) | failed scripts |\n|---|---|---|---|---|---|---|---|---|";
console.log("### Per model and mode\n\n" + H);
for (const [k, rs] of group((r) => `${r.model} ${r.mode}`)) console.log(line(k, rs));
console.log("\n### Per task\n\n" + H);
for (const [k, rs] of [...group((r) => `${r.task.split("-")[0]} ${r.model.replace("anthropic/claude-", "")} ${r.mode}`)].sort()) console.log(line(k, rs));

// C1 (prompt caching) from cache.tsv next to each results.tsv, written for ader rows only.
const cache = [];
for (const f of process.argv.slice(2)) {
  const c = f.replace(/results\.tsv$/, "cache.tsv"); if (!existsSync(c)) continue;
  const model = rows.find((r) => r.src === f)?.model ?? "?";
  const [head, ...lines] = readFileSync(c, "utf8").replace(/\n+$/, "").split("\n"); const cols = head.split("\t");
  for (const l of lines) { const v = l.split("\t"); if (v.length >= 4) cache.push({ ...Object.fromEntries(cols.map((k, i) => [k, v[i]])), model }); }
}
if (cache.length) {
  console.log("\n### Prompt caching (C1: same prefix hash, cache-read share of the prompt from turn 2 on)\n\n| | PASS | FAIL | NA | cache-read share from turn 2 (median) |\n|---|---|---|---|---|");
  const g = new Map();
  for (const r of cache) { const k = `${r.task.split("-")[0]} ${r.model.replace("anthropic/claude-", "")} ${r.mode}`; if (!g.has(k)) g.set(k, []); g.get(k).push(r); }
  for (const [k, rs] of [...g].sort()) {
    const n = (v) => rs.filter((r) => r.c1 === v).length, sh = rs.filter((r) => r.share !== "").map((r) => Number(r.share));
    console.log(`| ${k} | ${n("PASS")} | ${n("FAIL")} | ${n("NA")} | ${sh.length ? med(sh).toFixed(3) : "-"} |`);
  }
}
