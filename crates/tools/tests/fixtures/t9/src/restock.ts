import type { StockLevel } from "./stock";
import { getStock } from "./stock";
import { oldLog } from "./legacy";

export const REORDER_POINT = 5;

export function needsRestock(sku: string): boolean {
  const s: StockLevel = getStock(sku);
  const low = s.available < REORDER_POINT;
  if (low) oldLog("restock.low", sku, s.available);
  return low;
}
