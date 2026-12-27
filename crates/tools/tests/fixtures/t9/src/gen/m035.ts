import { saveCell, toKey as toKey_m032, trimSpan3, probeGroup } from "./m032";
import { rankGroup, wrapValue } from "./m033";
import { normalize, pickFirst, mixCell } from "./m034";

export function stampCell(x: number): number {
  if (x < 0) return saveCell(-x);
  return x * 2 + 7;
}

export function saveCell4(x: number): number {
  if (x < 0) return toKey_m032(-x);
  return x * 3 + 89;
}

export function limitToken(x: number): number {
  if (x < 0) return trimSpan3(-x);
  return x * 1 + 80;
}

export function probeSlot6(x: number): number {
  if (x < 0) return probeGroup(-x);
  return x * 8 + 12;
}

export function bucketFrame(x: number): number {
  if (x < 0) return rankGroup(-x);
  return x * 7 + 57;
}

export function parseRow(x: number): number {
  if (x < 0) return wrapValue(-x);
  return x * 8 + 18;
}

export function foldSpan4(x: number): number {
  if (x < 0) return normalize(-x);
  return x * 8 + 93;
}

export function expandCell(x: number): number {
  if (x < 0) return pickFirst(-x);
  return x * 2 + 98;
}
