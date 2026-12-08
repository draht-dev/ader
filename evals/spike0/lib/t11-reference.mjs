// Reference for T11.
//   node t11-reference.mjs expect < file.ts   prints the corrected source
//   node t11-reference.mjs apply [dir]        rewrites dir/src/services/*.ts in place
//   node t11-reference.mjs needs < file.ts    exit 0 if the file needs a change
import { readFileSync, readdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const num = (s) => Number(s.replace(/_/g, ""));
const CONFIG = /export const config = \{[^}]*\}/;
const TIMEOUT = /(^|[\s,{])(timeoutMs:\s*)([0-9_]+)/;
const field = (body, key) => { const m = body.match(new RegExp(`(?:^|[\\s,{])${key}:\\s*([0-9_]+)`)); return m ? num(m[1]) : 0; };

export function fix(src) {
  const m = src.match(CONFIG);
  if (!m) throw new Error("no config");
  const body = m[0];
  const min = field(body, "retries") * 1500 + field(body, "backoffMs");
  const cur = body.match(TIMEOUT);
  if (!cur) throw new Error("no timeoutMs");
  if (num(cur[3]) >= min) return src;
  const fixed = body.replace(TIMEOUT, (_, pre, key) => `${pre}${key}${min}`);
  return src.slice(0, m.index) + fixed + src.slice(m.index + body.length);
}

const [mode, dir = "."] = process.argv.slice(2);
if (mode === "expect" || mode === "needs") {
  const src = readFileSync(0, "utf8");
  const out = fix(src);
  if (mode === "expect") process.stdout.write(out); else process.exit(out === src ? 1 : 0);
} else if (mode === "apply") {
  const d = join(dir, "src/services");
  for (const f of readdirSync(d).filter((f) => f.endsWith(".ts"))) {
    const p = join(d, f);
    const src = readFileSync(p, "utf8");
    const out = fix(src);
    if (out !== src) writeFileSync(p, out);
  }
}
