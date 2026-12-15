export interface StockLevel {
  available: number;
  reserved: number;
}

const levels = new Map<string, StockLevel>();

function assertQuantity(qty: number): void {
  if (!Number.isInteger(qty) || qty <= 0) throw new RangeError(`invalid quantity: ${qty}`);
}

function level(sku: string): StockLevel {
  const l = levels.get(sku);
  if (!l) throw new Error(`unknown sku: ${sku}`);
  return l;
}

export function resetStock(initial: Record<string, number> = {}): void {
  levels.clear();
  for (const [sku, available] of Object.entries(initial)) levels.set(sku, { available, reserved: 0 });
}

export function getStock(sku: string): StockLevel {
  return { ...level(sku) };
}

/** Move `qty` from available to reserved. */
export function reserve(sku: string, qty: number): void {
  assertQuantity(qty);
  const l = level(sku);
  if (l.available < qty) throw new Error(`insufficient stock for ${sku}`);
  l.available -= qty;
  l.reserved += qty;
}

/** Move `qty` from reserved back to available. */
export function release(sku: string, qty: number): void {
  assertQuantity(qty);
  const l = level(sku);
  if (l.reserved < qty) throw new Error(`cannot release more than reserved for ${sku}`);
  l.reserved -= qty;
  l.available += qty;
}

/** Remove `qty` from reserved for good (goods shipped). */
export function commit(sku: string, qty: number): void {
  assertQuantity(qty);
  const l = level(sku);
  if (l.reserved < qty) throw new Error(`cannot commit more than reserved for ${sku}`);
  l.reserved -= qty;
}
