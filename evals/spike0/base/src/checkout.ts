import { addCents, formatCents } from "./money";
import { type CartLine, subtotal } from "./cart";
import { commit } from "./stock";
import { shippingCents } from "./shipping";
import { oldLog } from "./legacy";

export interface Receipt {
  totalCents: number;
  text: string;
}

export function checkout(lines: CartLine[], country: string): Receipt {
  const sub = subtotal(lines);
  const total = addCents(sub, shippingCents(sub, country));
  for (const l of lines) commit(l.sku, l.quantity);
  oldLog("checkout.done", total);
  return { totalCents: total, text: `Total: ${formatCents(total)}` };
}
