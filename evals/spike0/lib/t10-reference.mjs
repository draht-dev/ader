// Reference answer for T10. Usage: node t10-reference.mjs <ordersdir> [nodedup|nodiscount|first]
// The optional variant reproduces a classic mistake; used only to prove the traps matter.
import { readdirSync, readFileSync } from "node:fs";
const [dir, variant] = process.argv.slice(2);
const final = new Map();
let all = [];
for (const f of readdirSync(dir).filter((f) => f.endsWith(".json")).sort()) {
  for (const o of JSON.parse(readFileSync(`${dir}/${f}`, "utf8")).orders) {
    all.push(o);
    if (variant === "first" && final.has(o.id)) continue;
    final.set(o.id, o);
  }
}
const by = new Map();
for (const o of variant === "nodedup" ? all : final.values()) {
  if (o.status !== "paid") continue;
  const disc = variant === "nodiscount" ? 0 : o.discount_cents ?? 0;
  const rev = o.items.reduce((a, i) => a + i.qty * i.unit_cents, 0) - disc;
  const r = by.get(o.customer) ?? { customer: o.customer, revenue_cents: 0, orders: 0 };
  r.revenue_cents += rev;
  r.orders += 1;
  by.set(o.customer, r);
}
const rows = [...by.values()].sort((a, b) => b.revenue_cents - a.revenue_cents || (a.customer < b.customer ? -1 : a.customer > b.customer ? 1 : 0));
process.stdout.write(JSON.stringify(rows.slice(0, 5)));
