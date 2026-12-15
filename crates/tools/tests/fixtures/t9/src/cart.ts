import { addCents, formatCents } from "./money";
import { reserve } from "./stock";
import { oldLog } from "./legacy";

export interface CartLine {
  sku: string;
  unitCents: number;
  quantity: number;
}

export function subtotal(lines: CartLine[]): number {
  return lines.reduce((sum, l) => addCents(sum, l.unitCents * l.quantity), 0);
}

export function addToCart(lines: CartLine[], line: CartLine): CartLine[] {
  reserve(line.sku, line.quantity);
  oldLog("cart.add", line.sku, line.quantity);
  return [...lines, line];
}

export function describeCart(lines: CartLine[]): string {
  return `${lines.length} items, ${formatCents(subtotal(lines))}`;
}
