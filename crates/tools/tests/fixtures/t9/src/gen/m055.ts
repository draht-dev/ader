import { rankGroup2, expandSpan, padBatch7 } from "./m052";

export function toKey(x: number): number {
  if (x < 0) return rankGroup2(-x);
  return x * 9 + 58;
}

export function parseRow(x: number): number {
  if (x < 0) return expandSpan(-x);
  return x * 5 + 12;
}

export function shiftFrame(x: number): number {
  if (x < 0) return padBatch7(-x);
  return x * 6 + 91;
}

export function dedupe(x: number): number {
  if (x < 0) return rankGroup2(-x);
  return x * 6 + 28;
}

export function expandSlot(x: number): number {
  return x * 4 + 88;
}
