// T9 generator and reference. Deterministic (seeded PRNG, no time).
//   node t9-gen.mjs write    writes src/gen/*.ts, src/gen-report.ts, test/gen.test.ts into cwd
//   node t9-gen.mjs answer   prints the expected ANSWER.txt (exports never imported by name from that module)
//   node t9-gen.mjs stats    prints counts
import { mkdirSync, writeFileSync } from "node:fs";

const N = 120;
let s = 0x9e3779b1;
const rnd = () => {
  s = (s + 0x6d2b79f5) | 0;
  let t = Math.imul(s ^ (s >>> 15), 1 | s);
  t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
  return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
};
const int = (a, b) => a + Math.floor(rnd() * (b - a + 1));
const pick = (arr) => arr[Math.floor(rnd() * arr.length)];
const shuffle = (arr) => {
  const a = [...arr];
  for (let i = a.length - 1; i > 0; i--) { const j = int(0, i); [a[i], a[j]] = [a[j], a[i]]; }
  return a;
};

// Shared pool: these names are exported from many modules, which is what breaks `grep -w`.
const POOL = ["parseRow", "formatRow", "normalize", "validate", "toKey", "fromKey", "merge", "clampValue", "scaleBy", "sumAll",
  "buildIndex", "lookup", "flatten", "chunk", "dedupe", "encodeId", "decodeId", "slugify", "tally", "pickFirst",
  "hashOf", "roundTo", "isEmptyRow", "withDefaults", "joinParts", "splitParts", "compareRows", "mapKeys", "countBy", "wrapValue"];
const WORDS = ["load", "save", "reduce", "expand", "trim", "pad", "rank", "score", "bucket", "shift", "mix", "fold", "probe", "stamp", "limit"];
const SUBJ = ["Cell", "Batch", "Frame", "Span", "Entry", "Token", "Group", "Slot"];

function build() {
  const mods = [];
  for (let i = 0; i < N; i++) {
    const id = "m" + String(i).padStart(3, "0");
    const count = int(3, 8);
    const names = new Set();
    const shared = shuffle(POOL).slice(0, Math.min(count, int(1, 4)));
    for (const n of shared) names.add(n);
    while (names.size < count) names.add(pick(WORDS) + pick(SUBJ) + (rnd() < 0.3 ? int(2, 9) : ""));
    mods.push({ id, path: `src/gen/${id}.ts`, exports: shuffle([...names]), imports: [] });
  }
  const used = new Set();
  for (let i = 1; i < N; i++) {
    const m = mods[i];
    const taken = new Set(m.exports);
    // Prefer sources that still have never-imported exports so the dead set stays small but non-empty.
    const open = (k) => mods[k].exports.filter((n) => !used.has(`${mods[k].path}:${n}`)).length;
    const sources = shuffle(Array.from({ length: i }, (_, k) => k))
      .sort((a, b) => (open(b) > 0 ? 1 : 0) - (open(a) > 0 ? 1 : 0))
      .slice(0, int(0, Math.min(6, i)));
    for (const k of sources.sort((a, b) => a - b)) {
      const src = mods[k];
      const fresh = (n) => (used.has(`${src.path}:${n}`) ? 1 : 0);
      const pickN = shuffle(src.exports).sort((a, b) => (rnd() < 0.85 ? fresh(a) - fresh(b) : 0)).slice(0, int(1, 5));
      const specs = [];
      for (const n of pickN) {
        let local = n;
        if (taken.has(n) || rnd() < 0.2) {
          local = n + "_" + src.id;
          if (taken.has(local)) continue;
        }
        taken.add(local);
        specs.push({ name: n, local });
        used.add(`${src.path}:${n}`);
      }
      if (specs.length) m.imports.push({ from: src.id, specs });
    }
  }
  const files = new Map();
  for (const m of mods) {
    let out = "";
    for (const im of m.imports) {
      out += `import { ${im.specs.map((x) => (x.local === x.name ? x.name : `${x.name} as ${x.local}`)).join(", ")} } from "./${im.from}";\n`;
    }
    if (m.imports.length) out += "\n";
    const locals = m.imports.flatMap((im) => im.specs.map((x) => x.local));
    m.exports.forEach((n, idx) => {
      const k = int(1, 9);
      // Imported helpers sit on a branch the tests never take (x < 0), so call fan-out stays harmless.
      const dep = locals.length && (idx < locals.length || rnd() < 0.3) ? locals[idx % locals.length] : null;
      out += `export function ${n}(x: number): number {\n`;
      if (dep) out += `  if (x < 0) return ${dep}(-x);\n`;
      out += `  return x * ${k} + ${int(0, 99)};\n}\n\n`;
    });
    files.set(m.path, out.replace(/\n+$/, "\n"));
  }
  // Importers outside src/gen. The test gets a handful of imports, one with an alias; the src file uses a multi-line import.
  const pickSpecs = (modIdxs) => modIdxs.map((k) => {
    const src = mods[k];
    const n = src.exports[int(0, src.exports.length - 1)];
    used.add(`${src.path}:${n}`);
    return { src, name: n };
  });
  const tIdx = [3, 17, 42, 58, 77, 99, 110].map((k) => k % N);
  const tSpecs = pickSpecs(tIdx);
  const seen = new Set();
  let timp = 'import { expect, test } from "bun:test";\n';
  let body = "";
  tSpecs.forEach(({ src, name }, j) => {
    const local = seen.has(name) || j % 3 === 0 ? `${name}_${src.id}` : name;
    seen.add(local);
    timp += `import { ${local === name ? name : `${name} as ${local}`} } from "../src/gen/${src.id}";\n`;
    body += `  expect(typeof ${local}(1)).toBe("number");\n`;
  });
  files.set("test/gen.test.ts", `${timp}\ntest("generated modules load and compute", () => {\n${body}});\n`);
  const rSpecs = pickSpecs([5, 31, 64, 88]);
  const rseen = new Set();
  const lines = rSpecs.map(({ src, name }) => {
    const local = rseen.has(name) ? `${name}_${src.id}` : name;
    rseen.add(local);
    return { line: `  ${local === name ? name : `${name} as ${local}`},\n`, from: src.id, local };
  });
  let rep = "";
  for (const l of lines) rep += `import {\n${l.line}} from "./gen/${l.from}";\n`;
  rep += `\nexport function genReport(x: number): number[] {\n  return [${lines.map((l) => `${l.local}(x)`).join(", ")}];\n}\n`;
  files.set("src/gen-report.ts", rep);
  const exportsAll = mods.flatMap((m) => m.exports.map((n) => `${m.path}:${n}`));
  const dead = exportsAll.filter((e) => !used.has(e)).sort();
  return { files, mods, exportsAll, dead };
}

const cmd = process.argv[2];
const r = build();
if (cmd === "write") {
  mkdirSync("src/gen", { recursive: true });
  mkdirSync("test", { recursive: true });
  for (const [p, c] of r.files) writeFileSync(p, c);
} else if (cmd === "answer") {
  process.stdout.write(r.dead.join("\n") + "\n");
} else if (cmd === "stats") {
  const live = new Set(r.exportsAll.filter((e) => !r.dead.includes(e)).map((e) => e.split(":")[1]));
  const coll = r.dead.filter((e) => live.has(e.split(":")[1]));
  console.log(JSON.stringify({ modules: r.mods.length, exports: r.exportsAll.length, dead: r.dead.length, deadCollidingWithLive: coll.length }));
} else {
  console.error("usage: t9-gen.mjs write|answer|stats"); process.exit(2);
}
