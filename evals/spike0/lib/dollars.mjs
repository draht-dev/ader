// Exact dollar arithmetic for the kit's budget decisions. Money is an integer number of nano-dollars (BigInt here, plain
// integers in bash: 2^62 nano-dollars is about $4.6e9), never a float and never a rounded display value.
//   budget <decimal>   a budget in USD -> nano-dollars, rounded DOWN (never more budget than was given); exit 1 if it is not
//                      a plain non-negative decimal number
//   charge <number>   a cost in USD as the log holds it (a float) -> nano-dollars, rounded UP (never less than was charged)
//   format <nano>      nano-dollars -> the exact decimal in USD, without trailing zeros
//   spent <results.tsv>  "<sum> <largest>" of the cost_usd cells in nano-dollars (an empty cell, an unknown cost, adds nothing)
// A float cost is taken at 15 significant digits first: its own noise (0.00010750000000000001) is not a charge.
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

const NANO = 1_000_000_000n, LIMIT = 1n << 62n;

export function nanoOf(text, up) {
  const m = /^(\d*)(?:\.(\d*))?(?:e([+-]?\d+))?$/i.exec(String(text).trim());
  if (!m || !(m[1] || m[2])) throw new Error(`not a plain decimal number of dollars: ${JSON.stringify(String(text))}`);
  const frac = m[2] ?? "", exp = Number(m[3] ?? 0) - frac.length + 9;
  if (exp > 40) throw new Error(`too large: ${text}`);
  const digits = BigInt((m[1] ?? "") + frac || "0");
  let n;
  if (exp >= 0) n = digits * 10n ** BigInt(exp);
  else { const d = 10n ** BigInt(-exp); n = digits / d + (up && digits % d > 0n ? 1n : 0n); }
  if (n >= LIMIT) throw new Error(`too large: ${text}`);
  return n;
}

// The charge of one call: a JSON number of dollars, rounded up to the nano-dollar.
export function chargeNano(x) {
  if (typeof x !== "number" || !Number.isFinite(x) || x < 0) throw new Error(`not a cost: ${x}`);
  return nanoOf(Number(x.toPrecision(15)).toString(), true);
}

export function formatNano(n) {
  const frac = String(n % NANO).padStart(9, "0").replace(/0+$/, "");
  return frac ? `${n / NANO}.${frac}` : String(n / NANO);
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const [cmd, arg] = process.argv.slice(2);
  try {
    if (cmd === "budget") console.log(String(nanoOf(arg, false)));
    else if (cmd === "charge") {
      // Number("") is 0 and Number("0x10") is 16: the text must be a plain decimal before it is a number.
      if (!/^(\d+\.?\d*|\.\d+)(e[+-]?\d+)?$/i.test(String(arg ?? "").trim())) throw new Error(`not a cost: ${JSON.stringify(arg)}`);
      console.log(String(chargeNano(Number(arg))));
    }
    else if (cmd === "format") console.log(formatNano(BigInt(arg)));
    else if (cmd === "spent") {
      const [head, ...rows] = readFileSync(arg, "utf8").replace(/\n+$/, "").split("\n"), at = head.split("\t").indexOf("cost_usd");
      let sum = 0n, max = 0n;
      for (const r of rows) { const cell = r.split("\t")[at]; if (!cell) continue; const n = nanoOf(cell, true); sum += n; if (n > max) max = n; }
      console.log(`${sum} ${max}`);
    } else throw new Error("usage: dollars.mjs budget|charge|format|spent <arg>");
  } catch (e) { console.error(`dollars: ${e.message}`); process.exit(1); }
}
