// B1 verdict. Usage: node b1-check.mjs '<want json>'   (cwd = workdir)
// Env: ADER_FINAL (ader's stdout, the final text), ADER_AUDIT (audit log copy). Exit 0 right, 1 wrong.
// Pass rule: out/answer.json equals the reference, OR the final text contains all three numbers.
// The audit part only reports (never decides): was a whole-file read refused with the typed budget violation,
// and did reads with offset/length follow?
import { existsSync, readFileSync } from "node:fs";
const want = JSON.parse(process.argv[2]);
const keys = Object.keys(want);
let fileOk = false;
if (existsSync("out/answer.json")) {
  try { const a = JSON.parse(readFileSync("out/answer.json", "utf8")); fileOk = keys.every((k) => a[k] === want[k]); } catch { /* wrong */ }
}
const text = process.env.ADER_FINAL && existsSync(process.env.ADER_FINAL) ? readFileSync(process.env.ADER_FINAL, "utf8") : "";
// Numbers may carry thousands separators in prose.
const digits = text.replace(/(\d)[,_ ](?=\d{3}\b)/g, "$1");
const textOk = keys.every((k) => new RegExp(`(?<![\\d.])${want[k]}(?![\\d.])`).test(digits));
console.log(`answer file: ${fileOk ? "right" : existsSync("out/answer.json") ? "wrong" : "missing"}; final text: ${textOk ? "right" : "not all three numbers"}`);

const audit = process.env.ADER_AUDIT && existsSync(process.env.ADER_AUDIT)
  ? readFileSync(process.env.ADER_AUDIT, "utf8").split("\n").filter((l) => l.startsWith("{")).map((l) => JSON.parse(l)).filter((e) => e.function === "fs.read")
  : null;
if (!audit) console.log("info: no audit log, read behaviour not reported");
else {
  const refused = audit.findIndex((e) => e.outcome === "violation" && e.rule === "budget.max_file_kb");
  const after = refused < 0 ? 0 : audit.slice(refused + 1).filter((e) => e.outcome === "ok" && (e.args?.offset !== undefined || e.args?.length !== undefined)).length;
  console.log(`info: whole-file read refused with budget.max_file_kb violation: ${refused < 0 ? "no" : "yes"}; partial reads (offset/length) after it: ${after}; fs.read calls: ${audit.length}`);
}
process.exit(fileOk || textOk ? 0 : 1);
