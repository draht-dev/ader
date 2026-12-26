// node lib/compare.mjs a.tsv b.tsv [modeA=ader] [modeB=ader]
// B minus A. Pair on task and repeat, never by row order or by outcome.
import { realpathSync } from "node:fs";
import { pathToFileURL } from "node:url";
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

// Each pair is [A, B]. A missing count is NaN and makes only its own metric unknown.
const count = x => /^\d+$/.test(x) ? Number(x) : NaN;
const passed = r => r.pass === "PASS" ? 100 : 0;
const metrics = [
  { value: passed, limit: 100 },
  { value: r => spikeTokens(r) ?? NaN, relative: true },
  { value: r => count(r.turns), relative: true },
  { value: r => count(r.codemode_failed) },
];

// Two-sided 95% quantiles of Student's t for 1 to 30 degrees of freedom. Beyond that
// 1.96 + 2.4 / df is off by less than 0.003.
const T95 = [12.706, 4.303, 3.182, 2.776, 2.571, 2.447, 2.365, 2.306, 2.262, 2.228, 2.201, 2.179, 2.160, 2.145,
  2.131, 2.120, 2.110, 2.101, 2.093, 2.086, 2.080, 2.074, 2.069, 2.064, 2.060, 2.056, 2.052, 2.048, 2.045, 2.042];
const quantile = df => T95[Math.floor(df + 1e-9) - 1] ?? 1.96 + 2.4 / df;
const sum = xs => xs.reduce((total, x) => total + x, 0);
const mean = xs => sum(xs) / xs.length;

// The change from A to B with a 95% paired t interval. `tasks` holds the [A, B] pairs of each task. Every
// task counts once, whatever its number of repeats, and only the spread between repeats of the same task
// counts as noise. `relative` divides by A: the sums are divided, not each task, and the noise is that of
// B - A - change * A (the delta method). The degrees of freedom are Welch-Satterthwaite's, because the
// spread differs from task to task.
export function change(tasks, relative) {
  const base = sum(tasks.map(pairs => relative ? mean(pairs.map(([a]) => a)) : 1));
  const estimate = sum(tasks.map(pairs => mean(pairs.map(([a, b]) => b - a)))) / base;
  if (tasks.some(pairs => pairs.length < 2)) return { estimate };
  const spread = tasks.map(pairs => {
    const noise = pairs.map(([a, b]) => b - a - (relative ? estimate * a : 0));
    const middle = mean(noise);
    return sum(noise.map(x => (x - middle) ** 2)) / (pairs.length - 1) / pairs.length;
  });
  const variance = sum(spread);
  const df = variance ** 2 / sum(spread.map((v, i) => v ** 2 / (tasks[i].length - 1)));
  const half = variance === 0 ? 0 : quantile(df) * Math.sqrt(variance) / base;
  return { estimate, lo: estimate - half, hi: estimate + half };
}

function cell({ estimate, lo, hi }, percent, limit = Infinity) {
  if (!Number.isFinite(estimate)) return "-";
  const display = x => Number((percent ? 100 * x : x).toFixed(3)) + (percent ? "%" : "");
  if (lo === undefined) return display(estimate) + " (one pair, no interval)";
  const note = lo <= 0 && hi >= 0 ? " no difference shown" : "";
  return display(estimate) + " [" + display(Math.max(lo, -limit)) + ", " + display(Math.min(hi, limit)) + "]" + note;
}

function row(label, tasks, overall) {
  const cells = metrics.map(({ value, relative, limit }) => {
    const percent = overall && relative === true;
    return cell(change(tasks.map(pairs => pairs.map(pair => pair.map(value))), percent), percent, limit);
  });
  return "| " + [label, sum(tasks.map(pairs => pairs.length)), ...cells].join(" | ") + " |";
}

function main() {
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
    tasks.set(task, reps.map(rep => [x.get(rep), y.get(rep)]));
  }
  console.log("B versus A [95% paired t interval]. Overall tokens and turns are relative changes.");
  console.log("| task | pairs | strict success (pp) | Spike 0 tokens | turns | failed scripts per run |");
  console.log("|---|---|---|---|---|---|");
  // Sorted, so that the order of the rows in the files cannot change a rounding.
  console.log(row("all tasks", [...tasks.keys()].sort().map(task => tasks.get(task)), true));
  for (const [task, pairs] of tasks) console.log(row(task, [pairs], false));
}

if (process.argv[1] && import.meta.url === pathToFileURL(realpathSync(process.argv[1])).href) main();
