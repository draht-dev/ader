// The eval gate table. Usage: node gate-table.mjs results/<run>/results.tsv [...]   (cache.tsv is read next to each)
// One row per task and mode, in the order they ran. Columns: answer ok (PASS + SCRATCH) and strict pass (PASS only) as
// n/N, medians of turns, Spike 0 tokens, budget tokens, cost and cache-read share (turn 2 on),
// and the C1 verdicts. A row that did not run (budget stop) is simply missing.
import { existsSync, readFileSync } from "node:fs";
import { readTsv as read, spikeTokens } from "./results.mjs";
const args = process.argv.slice(2);
const suite = args[0] === "--suite";
const [, model, repeats, benchmark] = suite ? args.splice(0, 4) : [];
const groups = new Map();
for (const f of args) {
  const cf = f.replace(/results\.tsv$/, "cache.tsv"), cache = new Map((existsSync(cf) ? read(cf) : []).map((r) => [`${r.task} ${r.mode} ${r.rep}`, r]));
  for (const r of read(f)) {
    const k = `${r.task} ${r.mode}`; if (!groups.has(k)) groups.set(k, []);
    groups.get(k).push({ ...r, c: cache.get(`${r.task} ${r.mode} ${r.rep}`) ?? {} });
  }
}
const med = (xs) => { const s = [...xs].sort((a, b) => a - b); return s.length ? (s.length % 2 ? s[(s.length - 1) / 2] : (s[s.length / 2 - 1] + s[s.length / 2]) / 2) : null; };
const n = (x) => Number(x) || 0;
console.log("| task | mode | answer ok | strict pass | turns (median) | Spike 0 tokens (median) | budget tokens (median) | cost USD (median) | cache-read share (median) | C1 pass/fail/n.a. | failed scripts | benchmark / vs draht code |\n|---|---|---|---|---|---|---|---|---|---|---|---|");
for (const [k, rs] of groups) {
  const [task, mode] = k.split(" "), N = rs.length;
  const shares = rs.filter((r) => r.c.share).map((r) => Number(r.c.share));
  // An empty cell is a count or cost the provider did not report: unknown, shown as "-", never as 0.
  const reported = rs.every(r => spikeTokens(r) !== null);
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
  const failures = rs.every(r => /^\d+$/.test(r.codemode_failed)) ? rs.reduce((sum, r) => sum + Number(r.codemode_failed), 0) : "-";
  const turns = rs.every(r => /^\d+$/.test(r.turns)) ? med(rs.map(r => Number(r.turns))) : "-";
  console.log(`| ${task} | ${mode} | ${rs.filter((r) => r.pass === "PASS" || r.pass === "SCRATCH").length}/${N} | ${rs.filter((r) => r.pass === "PASS").length}/${N} | ${turns} | ${spike} | ${budget} | ${cost} | ${share === null ? "-" : share.toFixed(2)} | ${c1("PASS")}/${c1("FAIL")}/${c1("NA")} | ${failures} | |`);
}

if (suite) {
  const { models, repeats: baseRepeats } = JSON.parse(readFileSync(new URL("../spike0-baseline.json", import.meta.url)));
  const { startup_ms, rss_kib } = JSON.parse(readFileSync(benchmark));
  const all = [...groups.values()].flat();
  const baseline = models[model];
  const summary = (label, mode, result, score = "-", c1 = "-") =>
    console.log(`| ${label} | ${mode} | - | ${score} | - | - | - | - | - | ${c1} | - | ${result} |`);
  for (const mode of ["ader", "ader0"]) {
    for (const size of [8, 11]) {
      const tasks = Array.from({ length: size }, (_, i) =>
        all.filter(row => row.mode === mode && row.task.startsWith("T" + (i + 1) + "-")));
      const rows = tasks.flat(), pass = rows.filter(row => row.pass === "PASS").length;
      const complete = tasks.every(rs => rs.length === Number(repeats) &&
        new Set(rs.map(r => r.rep)).size === rs.length && rs.every(r => r.rep >= 1 && r.rep <= Number(repeats)));
      let result = complete ? "no matching baseline" : "INCOMPLETE";
      if (complete && baseline) {
        const base = baseline.slice(0, size).reduce((a, b) => a + b, 0), total = size * baseRepeats;
        const verdict = pass * total >= base * rows.length ? "PASS" : "FAIL";
        result = `${verdict} vs ${base}/${total}`;
      }
      summary("T1–T" + size, mode, result, pass + "/" + rows.length);
    }
  }
  const counts = ["PASS", "FAIL", "NA"].map(v => all.filter(r => r.c.c1 === v).length);
  summary("C1", "all", counts.reduce((x, y) => x + y, 0) === all.length ? "per run" : "INCOMPLETE", "-", counts.join("/"));
  const mean = startup_ms.reduce((a, b) => a + b, 0) / startup_ms.length;
  summary("startup", "--version", mean.toFixed(2) + " ms mean");
  summary("idle RSS", "RPC", (med(rss_kib) / 1024).toFixed(2) + " MiB median");
}
