import { reduceCell, trimGroup } from "./m085";
import { expandBatch9, reduceBatch5, isEmptyRow, mapKeys, clampValue } from "./m088";
import { probeFrame7 } from "./m089";

export function padEntry(x: number): number {
  if (x < 0) return reduceCell(-x);
  return x * 2 + 14;
}

export function bucketEntry(x: number): number {
  if (x < 0) return trimGroup(-x);
  return x * 4 + 52;
}

export function roundTo(x: number): number {
  if (x < 0) return expandBatch9(-x);
  return x * 3 + 59;
}

export function trimFrame7(x: number): number {
  if (x < 0) return reduceBatch5(-x);
  return x * 9 + 7;
}
