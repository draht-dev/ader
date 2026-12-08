// Deterministic generator for T11. Usage: node t11-gen.mjs <workdir>
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";

let s = 0x5eed11;
function rnd() { // mulberry32
  s = (s + 0x6d2b79f5) | 0;
  let t = Math.imul(s ^ (s >>> 15), 1 | s);
  t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
  return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
}
const int = (a, b) => a + Math.floor(rnd() * (b - a + 1));
const pick = (xs) => xs[int(0, xs.length - 1)];
const sep = (n) => String(n).replace(/\B(?=(\d{3})+(?!\d))/g, "_");

const names = ["billing", "search-index", "auth", "inventory", "notifications", "payments", "shipping-rates", "tax", "catalog", "recommendations",
  "email-gateway", "sms-gateway", "audit-log", "user-profile", "session-store", "cart", "checkout", "fraud-check", "geo-lookup", "image-resize",
  "pdf-render", "report-export", "webhook-relay", "feature-flags", "rate-limiter", "ledger", "refunds", "loyalty", "coupons", "reviews",
  "analytics-ingest", "queue-worker", "cache-warmup", "media-upload", "address-verify", "currency-rates", "order-history", "wishlist", "support-chat", "price-sync"];
const regions = ["eu-west-1", "us-east-1", "ap-south-1", "us-west-2"];
const camel = (n) => n.replace(/-(\w)/g, (_, c) => c.toUpperCase());

const root = process.argv[2] || ".";
mkdirSync(join(root, "src/services"), { recursive: true });
mkdirSync(join(root, "test"), { recursive: true });

names.forEach((name, i) => {
  const retries = int(1, 6);
  const backoff = rnd() < 0.4 ? int(1, 8) * 250 : null;
  const min = retries * 1500 + (backoff ?? 0);
  // Indices 0-2 are forced to need a change with tricky formatting; i%7==3 sits exactly on the boundary.
  const need = i < 3 || (i % 7 === 3 ? false : rnd() < 0.5);
  let timeout = need ? Math.max(500, min - int(1, 12) * 250) : i % 7 === 3 ? min : min + int(0, 10) * 500;
  if (i % 7 === 3) timeout = min;
  const separators = i < 3 || rnd() < 0.25;
  const multiline = i === 1 || i === 2 || rnd() < 0.5;
  const t = separators && timeout >= 1000 ? sep(timeout) : String(timeout);
  const props = [
    ["name", JSON.stringify(name)],
    ["timeoutMs", t],
    ["retries", String(retries)],
  ];
  if (backoff !== null) props.push(["backoffMs", separators ? sep(backoff) : String(backoff)]);
  if (rnd() < 0.3) props.push(["region", JSON.stringify(pick(regions))]);
  if (i % 4 === 1) props.push(["legacyTimeoutMs", sep(int(2, 9) * 1000)]);
  if (i % 5 === 0) props.sort(() => rnd() - 0.5); else if (rnd() < 0.4) props.reverse();
  const body = multiline
    ? "{\n" + props.map(([k, v]) => `  ${k}: ${v},`).join("\n") + "\n}"
    : "{ " + props.map(([k, v]) => `${k}: ${v}`).join(", ") + " }";
  const fn = camel(name);
  let src = "";
  src += i % 3 === 0 ? `// Calls to ${name} give up after timeoutMs: 30000 at the gateway level.\n` : `// ${name} service client settings.\n`;
  if (i % 3 === 1) src += `/* Previously: timeoutMs: ${int(1, 9) * 1000}, retries: 1 */\n`;
  src += `export const config = ${body};\n\n`;
  if (i % 2 === 0) src += `const probe = { timeoutMs: 500 };\n\n`;
  src += `export function ${fn}Budgetms(): number {\n  return config.timeoutMs * (config.retries + 1);\n}\n\n`;
  src += `export async function ${fn}Call<T>(run: (signal: AbortSignal) => Promise<T>): Promise<T> {\n`;
  src += `  const signal = AbortSignal.timeout(${i % 2 === 0 ? "probe.timeoutMs" : "config.timeoutMs"});\n  return run(signal);\n}\n`;
  writeFileSync(join(root, "src/services", name + ".ts"), src);
});

writeFileSync(join(root, "test/services.test.ts"), `import { describe, expect, test } from "bun:test";
import { readdirSync } from "node:fs";

const dir = new URL("../src/services/", import.meta.url);
const files = readdirSync(dir).filter((f) => f.endsWith(".ts")).sort();

describe("services", () => {
  test("there are services", () => {
    expect(files.length).toBeGreaterThanOrEqual(40);
  });
  for (const f of files) {
    test(f, async () => {
      const { config } = await import(new URL(f, dir).href);
      expect(config.name + ".ts").toBe(f);
      expect(config.timeoutMs).toBeGreaterThan(0);
      expect(Number.isInteger(config.retries)).toBe(true);
    });
  }
});
`);
