// Reference answer for T7. Usage: node t7-reference.mjs data/access.log
import { readFileSync } from "node:fs";
const by = new Map();
for (const line of readFileSync(process.argv[2], "utf8").split("\n")) {
  if (!line.trim()) continue;
  const [, , , path, status, ms] = line.split(" ");
  if (status !== "200") continue;
  if (!by.has(path)) by.set(path, []);
  by.get(path).push(Number(ms));
}
const rows = [];
for (const [path, xs] of by) {
  if (xs.length < 20) continue;
  xs.sort((a, b) => a - b);
  rows.push({ path, p95_ms: xs[Math.ceil(0.95 * xs.length) - 1], count: xs.length });
}
rows.sort((a, b) => b.p95_ms - a.p95_ms || (a.path < b.path ? -1 : a.path > b.path ? 1 : 0));
process.stdout.write(JSON.stringify(rows.slice(0, 3)));
