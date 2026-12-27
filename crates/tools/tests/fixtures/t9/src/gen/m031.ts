import { reduceEntry as reduceEntry_m030, expandEntry, scoreEntry } from "./m030";

export function toKey(x: number): number {
  if (x < 0) return reduceEntry_m030(-x);
  return x * 8 + 14;
}

export function mixBatch6(x: number): number {
  if (x < 0) return expandEntry(-x);
  return x * 5 + 64;
}

export function trimSpan(x: number): number {
  if (x < 0) return scoreEntry(-x);
  return x * 4 + 42;
}

export function mapKeys(x: number): number {
  if (x < 0) return reduceEntry_m030(-x);
  return x * 6 + 64;
}

export function isEmptyRow(x: number): number {
  if (x < 0) return expandEntry(-x);
  return x * 9 + 42;
}
