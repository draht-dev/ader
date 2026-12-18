// The M1 gate table. Usage: node gate-table.mjs results/<run>/results.tsv [...]   (cache.tsv is read next to each)
// One row per task and mode, in the order they ran. Columns: answer ok (PASS + SCRATCH) and strict pass (PASS only) as
// n/N, medians of turns, Spike 0 tokens, budget tokens, cost and cache-read share (turn 2 on),
// and the C1 verdicts. A row that did not run (budget stop) is simply missing.
import { existsSync, readFileSync } from "node:fs";
const read = (f) => { const [h, ...ls] = readFileSync(f, "utf8").replace(/\n+$/, "").split("\n"); const c = h.split("\t"); return ls.map((l) => Object.fromEntries(l.split("\t").map((v, i) => [c[i], v]))); };
const groups = new Map();
for (const f of process.argv.slice(2)) {
  const cf = f.replace(/results\.tsv$/, "cache.tsv"), cache = new Map((existsSync(cf) ? read(cf) : []).map((r) => [`${r.task} ${r.mode} ${r.rep}`, r]));
  for (const r of read(f)) {
    const k = `${r.task} ${r.mode}`; if (!groups.has(k)) groups.set(k, []);
    groups.get(k).push({ ...r, c: cache.get(`${r.task} ${r.mode} ${r.rep}`) ?? {} });
  }
}
const med = (xs) => { const s = [...xs].sort((a, b) => a - b); return s.length ? (s.length % 2 ? s[(s.length - 1) / 2] : (s[s.length / 2 - 1] + s[s.length / 2]) / 2) : null; };
const n = (x) => Number(x) || 0;
const spikeTokens = (r) => n(r.input) + n(r.cache_read) + n(r.output);
console.log("| task | mode | answer ok | strict pass | turns (median) | Spike 0 tokens (median) | budget tokens (median) | cost USD (median) | cache-read share (median) | C1 pass/fail/n.a. |\n|---|---|---|---|---|---|---|---|---|---|");
for (const [k, rs] of groups) {
  const [task, mode] = k.split(" "), N = rs.length;
  const shares = rs.filter((r) => r.c.share).map((r) => Number(r.c.share));
  // An empty cell is a count or cost the provider did not report: unknown, shown as "-", never as 0.
  const reported = rs.every((r) => [r.input, r.cache_read, r.output].every((x) => /^\d+$/.test(x)));
  const cost = rs.every((r) => /^[\d.e-]+$/.test(r.cost_usd)) ? med(rs.map((r) => n(r.cost_usd))).toFixed(4) : "-", share = med(shares);
  const c1 = (v) => rs.filter((r) => r.c.c1 === v).length;
  const spike = reported ? Math.round(med(rs.map(spikeTokens))) : "-";
  // Budget tokens: what ader counted against budget.tokens, from the session's summary (column budget_tokens of
  // results.tsv; empty when the provider reported none). Rows from before that column: Spike 0 tokens plus the
  // cache writes of cache.tsv; missing cache data (no cache.tsv row) is not zero writes, an empty cell is a provider
  // that reports no writes, which ader's budget counts as 0.
  const budget = rs.every((r) => r.budget_tokens !== undefined)
    ? (rs.every((r) => /^\d+$/.test(r.budget_tokens)) ? Math.round(med(rs.map((r) => Number(r.budget_tokens)))) : "-")
    : reported && rs.every((r) => r.c.cache_write === "" || /^\d+$/.test(r.c.cache_write))
      ? Math.round(med(rs.map((r) => spikeTokens(r) + Number(r.c.cache_write)))) : "-";
  console.log(`| ${task} | ${mode} | ${rs.filter((r) => r.pass === "PASS" || r.pass === "SCRATCH").length}/${N} | ${rs.filter((r) => r.pass === "PASS").length}/${N} | ${med(rs.map((r) => n(r.turns)))} | ${spike} | ${budget} | ${cost} | ${share === null ? "-" : share.toFixed(2)} | ${c1("PASS")}/${c1("FAIL")}/${c1("NA")} |`);
}
