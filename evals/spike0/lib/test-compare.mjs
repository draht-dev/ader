// Exercise the CLI with real TSV files. Reversed rows make positional pairing fail.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { change } from "./compare.mjs";

const dir = mkdtempSync(join(tmpdir(), "paired-"));
try {
  const write = (name, rows) => {
    const file = join(dir, name);
    const header = "task mode rep pass turns input cache_read output codemode_failed".split(" ");
    writeFileSync(file, [header, ...rows].map(r => r.join("\t")).join("\n") + "\n");
    return file;
  };
  const rows = Array.from({ length: 5 }, (_, i) => ["T12", "ader", i+1, "PASS", i+1, 200*i, 8, 3, 0]);
  const run = (a, b, expected = 0) => {
    const cli = fileURLToPath(new URL("compare.mjs", import.meta.url));
    const result = spawnSync(process.execPath, [cli, write("a.tsv", a), write("b.tsv", b)], { encoding: "utf8" });
    assert.equal(result.status, expected, result.stderr);
    return result.stdout;
  };
  const taskRow = report => report.split("\n").find(line => line.startsWith("| T12 |"));
  const same = taskRow(run(rows, [...rows].reverse()));
  assert.equal(same.match(/0 \[0, 0\] no difference shown/g)?.length, 4);
  const worse = taskRow(run(rows, rows.map(([task, mode, rep,, turns, input]) =>
    [task, mode, rep, "FAIL", turns+2, input+5, 28, 8, 1])));
  for (const diff of [-100, 30, 2, 1]) assert.ok(worse.includes(diff + " [" + diff + ", " + diff + "]"), worse);
  assert.doesNotMatch(worse, /no difference shown/);
  const mixed = rows.map((r, i) => r.with(4, r[4] + (i % 2 ? -1 : 1)));
  const uncertain = run(rows, mixed);
  // Mean 0.2, standard error sqrt(1.2 / 5), t(4) = 2.776.
  assert.match(uncertain, /0\.2 \[-1\.16, 1\.56\] no difference shown/);
  assert.match(taskRow(run(rows.slice(0, 1), rows.slice(0, 1))), /0 \(one pair, no interval\)/);
  assert.equal(run(rows, mixed), uncertain);
  assert.match(taskRow(run(rows, rows.map(r => r.with(6, "")))), /\| - \|/);
  run(rows, rows.slice(1), 1);
  run(rows, [...rows, rows[0]], 1);
  console.log("OK   paired intervals (equal, worse, mixed, unknown, missing and duplicate repeats)");

  const compare = (a, b) => {
    const lines = run(a, b).split("\n").filter(line => /^\| (all tasks|T\d+) \|/.test(line));
    const cells = lines.map(line => line.split("|").slice(1, -1).map(s => s.trim()));
    assert.equal(cells[0][0], "all tasks");
    return cells;
  };
  // Each task saves 10%, 5%, 0% on its three runs. Only pooling across tasks
  // distinguishes this from zero. Standard error 0.8006%, t(26) = 2.056.
  const base = Array.from({ length: 13 }, (_, i) =>
    [1, 2, 3].map(rep => ["T" + (i+1), "ader", rep, "PASS", 20, 800, 100, 100, 0])).flat();
  const cheaper = base.map(r => r.with(4, 17 + r[2]).with(5, 650 + 50 * r[2]));
  const [all, ...tasks] = compare(base, cheaper);
  assert.equal(all[1], "39");
  assert.equal(tasks.length, 13);
  for (const task of tasks) {
    assert.match(task[3], /no difference shown/);
    assert.match(task[4], /no difference shown/);
  }
  assert.equal(all[3], "-5% [-6.646%, -3.354%]");
  assert.equal(all[4], all[3]);
  assert.deepEqual(compare(base, [...cheaper].reverse())[0], all);
  const nine = rows => rows.flatMap(r => [0, 3, 6].map(offset => r.with(2, r[2] + offset)));
  assert.equal(compare(nine(base), nine(cheaper))[0][3], "-5% [-5.794%, -4.206%]");

  // Two tasks of different sizes change in opposite directions. Each task gets
  // half the weight.
  const a = base.slice(0, 5).map((r, i) => r.with(3, i < 3 ? "PASS" : "FAIL").with(8, i < 3 ? 0 : 1));
  const b = a.map((r, i) => r.with(3, i < 3 ? "FAIL" : "PASS").with(8, i < 3 ? 1 : 0)
    .with(4, i < 3 ? 21 : 19).with(5, i < 3 ? 900 : 700));
  const zero = "0 [0, 0] no difference shown", zeroPct = "0% [0%, 0%] no difference shown";
  const [cancel] = compare(a, b);
  assert.deepEqual(cancel.slice(2), [zero, zeroPct, zeroPct, zero]);
  const [unknown] = compare(a, b.with(4, b[4].with(6, "").with(8, "")));
  assert.deepEqual(unknown.slice(2), [zero, "-", zeroPct, "-"]);

  // Token totals change from 1000+3000 to 1100+2700. Averaging the percentages would yield zero.
  const large = a.map(r => r[0] === "T1" ? r : r.with(5, 2800));
  const improved = large.map(r => r.with(3, "PASS").with(8, 0).with(5, r[0] === "T1" ? 900 : 2500));
  const [weighted] = compare(large, improved);
  assert.deepEqual(weighted.slice(2), ["50 [50, 50]", "-5% [-5%, -5%]", zeroPct, "-0.5 [-0.5, -0.5]"]);
  assert.equal(compare(a.map(r => r.with(4, 0)), b)[0][4], "-");
  console.log("OK   equal task weights, pooled signal, opposing effects and missing counts");

  // A 95% interval between two identical variants leaves out zero once in twenty times. Resampling three
  // repeats did so in 13% of the totals and 26% of the single tasks.
  let seed = 198;
  const uniform = () => {
    seed = (seed + 0x6D2B79F5) >>> 0;
    let x = Math.imul(seed ^ (seed >>> 15), 1 | seed);
    x = (x + Math.imul(x ^ (x >>> 7), 61 | x)) ^ x;
    return ((x ^ (x >>> 14)) >>> 0) / 2**32;
  };
  const normal = () => Math.sqrt(-2 * Math.log(1 - uniform())) * Math.cos(2 * Math.PI * uniform());
  const tokens = size => 1000 * size * Math.exp(0.3 * normal());
  const outside = ({ lo, hi }) => lo > 0 || hi < 0 ? 1 : 0;
  for (const repeats of [3, 9]) {
    let totals = 0, single = 0;
    for (let trial = 0; trial < 4000; trial++) {
      const same = Array.from({ length: 13 }, (_, i) =>
        Array.from({ length: repeats }, () => [tokens(i + 1), tokens(i + 1)]));
      totals += outside(change(same, true));
      single += outside(change([same[trial % 13]], false));
    }
    for (const rate of [totals / 4000, single / 4000]) {
      assert.ok(rate > 0.03 && rate < 0.065, repeats + " repeats: " + 100 * rate + "% false differences");
    }
  }
  console.log("OK   identical variants show a difference in about 5% of comparisons");
} finally {
  rmSync(dir, { recursive: true });
}
