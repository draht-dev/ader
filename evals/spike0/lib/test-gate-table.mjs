import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const dir = mkdtempSync(join(tmpdir(), "gate-table-"));
try {
  const table = fileURLToPath(new URL("gate-table.mjs", import.meta.url));
  const file = join(dir, "results.tsv"), bench = join(dir, "bench.json");
  writeFileSync(bench, JSON.stringify({ startup_ms: [1, 2, 3], rss_kib: [1024, 4096, 2048] }));
  const rows = Array.from({ length: 13 }, (_, i) =>
    [1, 2, 3].map(rep => ["T" + (i + 1) + "-fixture", "ader", rep, i >= 11 ? "FAIL" : "PASS", 3, 5, 6, 7])).flat();
  const report = (model = "haiku") => {
    const header = "task mode rep pass turns input cache_read output".split(" ");
    writeFileSync(file, [header, ...rows].map(r => r.join("\t")).join("\n") + "\n");
    return execFileSync(process.execPath, [table, "--suite", "anthropic/claude-" + model + "-5-5:low", "3", bench, file], { encoding: "utf8" });
  };
  assert.match(report(), /T1–T11 .*33\/33 .*PASS .*30\/33/);
  assert.match(report(), /startup .*2\.00 ms/);
  assert.match(report(), /idle RSS .*2\.00 MiB/);
  for (const i of [18, 27, 30]) rows[i][3] = "SCRATCH";
  assert.match(report(), /T1–T8 .*23\/24 .*PASS .*23\/24/);
  assert.match(report(), /T1–T11 .*30\/33 .*PASS .*30\/33/);
  assert.match(report("sonnet"), /T1–T11 .*30\/33 .*FAIL .*33\/33/);
  assert.match(report("other"), /T1–T11 .*no matching baseline/);
  rows.pop(); rows.splice(0, 1);
  assert.match(report(), /T1–T11 .*INCOMPLETE/);
  console.log("OK   Spike 0 baselines, coverage and benchmark units");
} finally {
  rmSync(dir, { recursive: true });
}
