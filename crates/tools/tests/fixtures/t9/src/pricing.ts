import { percentOf, subtractCents } from "./money";
import { oldLog } from "./legacy";

/** Apply a percentage discount. */
export function discounted(cents: number, pct: number): number {
  const off = percentOf(cents, pct);
  oldLog("pricing.discount", cents, pct, off);
  return subtractCents(cents, off);
}

/** German VAT included in a gross amount (19 %). */
export function vatIncluded(grossCents: number): number {
  return grossCents - Math.round(grossCents / 1.19);
}
