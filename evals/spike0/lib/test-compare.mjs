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
  const a = write("a.tsv", rows);
  const run = (b, expected = 0) => {
    const file = write("b.tsv", b);
    const result = spawnSync(process.execPath, [fileURLToPath(new URL("compare.mjs", import.meta.url)), a, file], { encoding: "utf8" });
    assert.equal(result.status, expected, result.stderr);
    return result.stdout;
  };
  const same = run([...rows].reverse());
  assert.equal(same.match(/0 \[0, 0\] no difference shown/g)?.length, 4);
  const worse = run(rows.map(([task, mode, rep,, turns, input]) => [task, mode, rep, "FAIL", turns+2, input+5, 28, 8, 1]));
  for (const diff of [-100, 30, 2, 1]) assert.ok(worse.includes(diff + " [" + diff + ", " + diff + "]"), worse);
  assert.doesNotMatch(worse, /no difference shown/);
  const mixed = rows.map((r, i) => r.with(4, r[4] + (i % 2 ? -1 : 1)));
  const uncertain = run(mixed);
  assert.match(uncertain, /0\.2 \[-0\.6, 1\] no difference shown/);
  assert.equal(run(mixed), uncertain);
  assert.match(run(rows.map(r => r.with(6, ""))), /\| - \|/);
  run(rows.slice(1), 1);
  run([...rows, rows[0]], 1);
  console.log("OK   paired bootstrap (equal, worse, mixed, unknown, missing and duplicate repeats)");
} finally {
  rmSync(dir, { recursive: true });
}
