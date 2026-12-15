import { getStock, type StockLevel } from './stock';
import { oldLog } from "./legacy";

export function inventoryReport(skus: string[]): Record<string, StockLevel> {
  const out: Record<string, StockLevel> = {};
  for (const sku of [...skus].sort()) out[sku] = getStock(sku);
  oldLog("inventory.report", skus.length);
  return out;
}
