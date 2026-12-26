// Resolve revisions before projecting onto a minute grid. Maintenance always wins.
import { mkdirSync, readdirSync, readFileSync } from "node:fs";
import { answer } from "./task-json.mjs";

const [mode, dir = "."] = process.argv.slice(2);
const latest = new Map(), services = new Map();
for (const file of readdirSync(dir + "/data/incidents")) {
  for (const row of JSON.parse(readFileSync(dir + "/data/incidents/" + file))) {
    if (!services.has(row.service)) services.set(row.service, new Uint8Array(10080));
    if (mode === "filter-first" && row.cancelled) continue;
    if (!latest.has(row.id) || latest.get(row.id).rev < row.rev) latest.set(row.id, row);
  }
}
for (const { service, kind, start, end, cancelled } of latest.values()) {
  if (cancelled) continue;
  const grid = services.get(service);
  for (let i = Math.max(start, 0); i < Math.min(end, grid.length); i++) grid[i] |= kind === "down" ? 1 : 2;
}
const totals = [];
for (const [service, grid] of services) {
  let minutes = 0, longest = 0, streak = 0;
  for (const mask of grid) {
    if (mask === 1) {
      minutes++;
      longest = Math.max(longest, ++streak);
    } else streak = 0;
  }
  totals.push({ service, minutes, longest });
}
totals.sort((a, b) => b.minutes - a.minutes || (a.service < b.service ? -1 : 1));
if (mode !== "check") mkdirSync("out", { recursive: true });
answer(mode, "out/downtime.json", totals);
