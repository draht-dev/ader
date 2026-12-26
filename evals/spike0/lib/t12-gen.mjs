// Fixed 32-bit sequence. Corrections deliberately move between services and shards.
import { mkdirSync, writeFileSync } from "node:fs";
let seed = 12;
const pick = n => ((seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0) % n);
const shards = Array.from({ length: 48 }, () => []);
const service = () => "api-" + pick(37);
for (let id = 0; id < 6000; id++) {
  const start = pick(11000) - 460;
  const event = { id, rev: 1, service: service(), kind: pick(7) ? "down" : "maintenance",
    start, end: start + 1 + pick(290), cancelled: false };
  shards[pick(shards.length)].push(event);
  if (id % 3 === 0) {
    shards[pick(shards.length)].push({ ...event, rev: 2, service: service(), cancelled: id % 9 === 0 });
  }
}
// A maintenance interval splits a boundary-spanning outage. Two cancelled-only services tie.
for (const [i, name] of ["edge", "idle-2", "idle-10"].entries()) {
  const event = { id: 7000 + i, rev: 1, service: name, kind: "down", start: -30, end: 10090, cancelled: i > 0 };
  shards[0].push(event);
  if (!i) shards[1].push({ ...event, id: 7010, kind: "maintenance", start: 5, end: 10077 });
}
mkdirSync("data/incidents", { recursive: true });
shards.forEach((xs, i) => writeFileSync("data/incidents/" + i + ".json", JSON.stringify(xs) + "\n"));
