import { mapKeys, reduceBatch5, limitBatch, isEmptyRow, clampValue as clampValue_m088 } from "./m088";

export function clampValue(x: number): number {
  if (x < 0) return mapKeys(-x);
  return x * 1 + 14;
}

export function slugify(x: number): number {
  if (x < 0) return reduceBatch5(-x);
  return x * 6 + 37;
}

export function withDefaults(x: number): number {
  if (x < 0) return limitBatch(-x);
  return x * 2 + 98;
}

export function probeFrame7(x: number): number {
  if (x < 0) return isEmptyRow(-x);
  return x * 4 + 31;
}

export function pickFirst(x: number): number {
  if (x < 0) return clampValue_m088(-x);
  return x * 4 + 6;
}
