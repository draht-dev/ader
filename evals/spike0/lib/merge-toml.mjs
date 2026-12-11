// Merge a task's ader.toml fragment over the kit's default config. Usage: node merge-toml.mjs base.toml fragment.toml
// Prints the merged file. Both files may only hold `[section]` headers, `key = value` on one line, blank lines and
// comments, which is all the kit writes. A key in the fragment replaces the same key of the same section (the value is
// copied as text, ader validates it); other keys and new sections are kept. Anything else is an error, not a guess.
import { readFileSync } from "node:fs";
const parse = (file) => {
  const out = new Map(); let sec = null;
  readFileSync(file, "utf8").split("\n").forEach((raw, i) => {
    const l = raw.trim(); let m;
    if (!l || l.startsWith("#")) return;
    if ((m = /^\[([A-Za-z0-9_.-]+)\]$/.exec(l))) { sec = m[1]; if (!out.has(sec)) out.set(sec, new Map()); }
    else if (sec && (m = /^([A-Za-z0-9_-]+)\s*=\s*(.+)$/.exec(l))) out.get(sec).set(m[1], m[2]);
    else { console.error(`${file}:${i + 1}: cannot merge this line: ${raw}`); process.exit(1); }
  });
  return out;
};
const [base, frag] = process.argv.slice(2).map(parse);
for (const [s, keys] of frag) { if (!base.has(s)) base.set(s, new Map()); for (const [k, v] of keys) base.get(s).set(k, v); }
console.log([...base].map(([s, keys]) => `[${s}]\n${[...keys].map(([k, v]) => `${k} = ${v}`).join("\n")}\n`).join("\n"));
