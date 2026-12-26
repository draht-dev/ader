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

// Keep both sides of the ratios in each pair. A missing count propagates through
// the means for its metric only, even if a particular draw skips that repeat.
const count = x => /^\d+$/.test(x) ? Number(x) : NaN;
function pair(a, b) {
  return [
    100 * (Number(b.pass === "PASS") - Number(a.pass === "PASS")),
    spikeTokens(a) ?? NaN, spikeTokens(b) ?? NaN,
    count(a.turns), count(b.turns),
    count(b.codemode_failed) - count(a.codemode_failed),
  ];
}

function means(rows, random) {
  const sums = rows[0].map(() => 0);
  for (let i = 0; i < rows.length; i++) {
    const row = rows[random ? Math.floor(random() * rows.length) : i];
    for (let j = 0; j < sums.length; j++) sums[j] += row[j];
  }
  return sums.map(sum => sum / rows.length);
}

function estimate(tasks, overall, random) {
  // Resample pairs only within each task. Each task contributes one mean, even
  // if repeat counts differ. Take ratios after summing the two sides separately.
  const [success, tokensA, tokensB, turnsA, turnsB, failed] = means(tasks.map(rows => means(rows, random)));
  const change = (a, b) => overall ? 100 * (b - a) / a : b - a;
  return [success, change(tokensA, tokensB), change(turnsA, turnsB), failed];
}

function interval(value, samples, percent) {
  if (!Number.isFinite(value) || !samples.every(Number.isFinite)) return "-";
  const display = x => Number(x.toFixed(3)) + (percent ? "%" : "");
  if (!samples.length) return display(value) + " (one pair per task, no interval)";
  samples.sort((a, b) => a - b);
  const lo = samples[249], hi = samples[9749];
  const note = lo <= 0 && hi >= 0 ? " no difference shown" : "";
  return display(value) + " [" + display(lo) + ", " + display(hi) + "]" + note;
}

function row(label, tasks, overall = false) {
  const values = estimate(tasks, overall);
  const samples = values.map(() => []);
  // One fixed stream per row, advancing across tasks. Each draw uses the same
  // repeat indices for A and B and for all four metrics.
  let seed = 198;
  const random = () => (seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0) / 2**32;
  if (tasks.some(rows => rows.length > 1)) {
    for (let i = 0; i < 10000; i++) {
      estimate(tasks, overall, random).forEach((value, j) => samples[j].push(value));
    }
  }
  const cells = values.map((value, i) => interval(value, samples[i], overall && (i === 1 || i === 2)));
  const pairs = tasks.reduce((sum, rows) => sum + rows.length, 0);
  return "| " + [label, pairs, ...cells].join(" | ") + " |";
}

const [a, b, modeA = "ader", modeB = "ader"] = process.argv.slice(2);
if (!a || !b) throw new Error("usage: node lib/compare.mjs A.tsv B.tsv [modeA] [modeB]");
const left = variant(a, modeA), right = variant(b, modeB);
const tasks = new Map();
for (const task of new Set([...left.keys(), ...right.keys()])) {
  const x = left.get(task), y = right.get(task);
  if (!x || !y || x.size !== y.size || [...x.keys()].some(rep => !y.has(rep))) {
    throw new Error("unpaired repeats for " + task);
  }
  const reps = [...x.keys()].sort((i, j) => i - j);
  tasks.set(task, reps.map(rep => pair(x.get(rep), y.get(rep))));
}
console.log("B versus A [95% paired bootstrap interval]. Overall tokens and turns are relative changes.");
console.log("| task | pairs | strict success (pp) | Spike 0 tokens | turns | failed scripts per run |");
console.log("|---|---|---|---|---|---|");
console.log(row("all tasks", [...tasks.keys()].sort().map(task => tasks.get(task)), true));
for (const [task, pairs] of tasks) console.log(row(task, [pairs]));
