// Deterministic order exports for T10. Usage: node t10-gen.mjs <outdir>  (writes <outdir>/2026-MM-DD.json)
import { mkdirSync, writeFileSync } from "node:fs";
let s = 1010;
const rnd = () => ((s = (s * 1103515245 + 12345) % 2147483648), s / 2147483648);
const int = (lo, hi) => lo + Math.floor(rnd() * (hi - lo + 1));
const pick = (xs) => xs[Math.floor(rnd() * xs.length)];
const pad = (n, w) => String(n).padStart(w, "0");
const customers = Array.from({ length: 40 }, (_, i) => `c-${pad(7 + i * 13, 4)}`);
const skus = Array.from({ length: 30 }, (_, i) => `SKU-${pad(100 + i * 7, 4)}`);
const price = Object.fromEntries(skus.map((k) => [k, int(3, 400) * 10 + pick([0, 5, 9])]));

const days = [];
let seq = 1;
for (let d = 0; d < 60; d++) {
  const dt = new Date(Date.UTC(2026, 2, 1 + d));
  const date = `2026-${pad(dt.getUTCMonth() + 1, 2)}-${pad(dt.getUTCDate(), 2)}`;
  const orders = [];
  for (let n = int(5, 25); n > 0; n--) {
    const items = Array.from({ length: int(1, 5) }, () => {
      const sku = pick(skus);
      return { sku, qty: rnd() < 0.1 ? 0 : int(1, 6), unit_cents: price[sku] };
    });
    const r = rnd();
    const o = {
      id: `o-${pad(seq++, 5)}`,
      customer: pick(customers),
      status: r < 0.72 ? "paid" : r < 0.87 ? "refunded" : "pending",
      currency: "EUR",
      items,
    };
    if (rnd() < 0.3) o.discount_cents = int(1, 40) * 100 + pick([0, 50]);
    orders.push(o);
  }
  days.push({ date, orders });
}

// Re-exports: same id in a later file with a changed status, the later file wins.
const gross = (o) => o.items.reduce((a, i) => a + i.qty * i.unit_cents, 0);
const big = days.slice(0, 50).flatMap((d, di) => d.orders.map((o) => ({ o, di }))).sort((a, b) => gross(b.o) - gross(a.o)).slice(0, 14);
const flip = { paid: "refunded", pending: "paid", refunded: "paid" };
for (const { o, di } of big.slice(0, 8)) {
  const dj = int(di + 1, 59);
  days[dj].orders.push({ ...o, items: o.items.map((i) => ({ ...i })), status: flip[o.status] });
}

mkdirSync(process.argv[2], { recursive: true });
days.forEach((d, i) => {
  const json = i % 3 === 0 ? JSON.stringify(d, null, 2) : JSON.stringify(d);
  writeFileSync(`${process.argv[2]}/${d.date}.json`, json + "\n");
});
