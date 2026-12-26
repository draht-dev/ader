// Exercise the CLI with real TSV files. Reversed rows make positional pairing fail.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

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
  assert.match(uncertain, /0\.2 \[-0\.6, 1\] no difference shown/);
  assert.equal(run(rows, mixed), uncertain);
  assert.match(taskRow(run(rows, rows.map(r => r.with(6, "")))), /\| - \|/);
  run(rows, rows.slice(1), 1);
  run(rows, [...rows, rows[0]], 1);
  console.log("OK   paired bootstrap (equal, worse, mixed, unknown, missing and duplicate repeats)");

  const compare = (a, b) => {
    const lines = run(a, b).split("\n").filter(line => /^\| (all tasks|T\d+) \|/.test(line));
    const cells = lines.map(line => line.split("|").slice(1, -1).map(s => s.trim()));
    assert.equal(cells[0][0], "all tasks");
    return cells;
  };
  // Each task saves 10%, 5%, 0% on its three runs. Only pooling across tasks
  // distinguishes this from zero. The token and turn changes share the same draws.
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
  assert.equal(all[3], "-5% [-6.282%, -3.718%]");
  assert.equal(all[4], all[3]);
  assert.deepEqual(compare(base, [...cheaper].reverse())[0], all);
  const nine = rows => rows.flatMap(r => [0, 3, 6].map(offset => r.with(2, r[2] + offset)));
  assert.equal(compare(nine(base), nine(cheaper))[0][3], "-5% [-5.726%, -4.274%]");

  // Two tasks of different sizes change in opposite directions. Each task gets
  // half the weight, and each draw must retain both tasks.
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
} finally {
  rmSync(dir, { recursive: true });
}
