// node lib/compare.mjs a.tsv b.tsv [modeA=ader] [modeB=ader]
// B minus A. Pair on task and repeat, never by row order or by outcome.
import { readTsv, spikeTokens } from "./results.mjs";

function variant(file, mode) {
  const tasks = new Map();
  for (const r of readTsv(file)) {
    if (r.mode !== mode) continue;
    if (!r.task || !/^[1-9]\d*$/.test(r.rep) || !["PASS", "SCRATCH", "FAIL"].includes(r.pass)) {
      throw new Error("invalid task, repeat or verdict in " + file);
    }
    if (!tasks.has(r.task)) tasks.set(r.task, new Map());
    const rows = tasks.get(r.task);
    if (rows.has(r.rep)) throw new Error("duplicate repeat for " + r.task);
    rows.set(r.rep, r);
  }
  if (!tasks.size) throw new Error("no rows for " + mode + " in " + file);
  return tasks;
}

const mean = xs => xs.reduce((sum, x) => sum + x, 0) / xs.length;
const display = x => Number(x.toFixed(3));
function interval(deltas) {
  if (deltas.includes(null)) return "-";
  const estimate = display(mean(deltas));
  if (deltas.length < 2) return estimate + " (one pair, no interval)";
  // Fixed stream for reproducibility. Draw whole paired differences with replacement.
  let seed = 198;
  const samples = Array.from({ length: 10000 }, () => mean(deltas.map(() => {
    seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
    return deltas[Math.floor((seed / 2**32) * deltas.length)];
  }))).sort((a, b) => a - b);
  const lo = samples[249], hi = samples[9749];
  const note = lo <= 0 && hi >= 0 ? " no difference shown" : "";
  return estimate + " [" + display(lo) + ", " + display(hi) + "]" + note;
}

const count = name => r => /^\d+$/.test(r[name]) ? Number(r[name]) : null;
const metrics = [r => r.pass === "PASS" ? 100 : 0, spikeTokens, count("turns"), count("codemode_failed")];
const [a, b, modeA = "ader", modeB = "ader"] = process.argv.slice(2);
if (!a || !b) throw new Error("usage: node lib/compare.mjs A.tsv B.tsv [modeA] [modeB]");
const left = variant(a, modeA), right = variant(b, modeB);
const table = [];
for (const task of new Set([...left.keys(), ...right.keys()])) {
  const x = left.get(task), y = right.get(task);
  if (!x || !y || x.size !== y.size || [...x.keys()].some(rep => !y.has(rep))) {
    throw new Error("unpaired repeats for " + task);
  }
  const reps = [...x.keys()].sort((i, j) => i - j);
  const cells = metrics.map(metric => interval(reps.map(rep => {
    const before = metric(x.get(rep)), after = metric(y.get(rep));
    return before === null || after === null ? null : after - before;
  })));
  table.push("| " + [task, reps.length, ...cells].join(" | ") + " |");
}
console.log("B minus A, paired mean differences [95% bootstrap interval].");
console.log("| task | pairs | strict success (pp) | Spike 0 tokens | turns | failed scripts |");
console.log("|---|---|---|---|---|---|");
console.log(table.join("\n"));
