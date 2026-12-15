// Annual stocktake helpers. Independent from ./stock on purpose.
export interface Count {
  sku: string;
  counted: number;
}

export function totalCounted(counts: Count[]): number {
  return counts.reduce((sum, c) => sum + c.counted, 0);
}
