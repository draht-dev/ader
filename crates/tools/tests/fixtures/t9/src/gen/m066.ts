import { toKey } from "./m064";

export function loadSlot(x: number): number {
  if (x < 0) return toKey(-x);
  return x * 4 + 87;
}

export function tally(x: number): number {
  return x * 4 + 85;
}

export function foldFrame(x: number): number {
  return x * 3 + 63;
}

export function bucketBatch4(x: number): number {
  return x * 7 + 46;
}

export function expandCell(x: number): number {
  return x * 4 + 2;
}
