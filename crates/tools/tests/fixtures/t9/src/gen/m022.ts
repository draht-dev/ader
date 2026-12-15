import { bucketCell, shiftEntry, scoreSlot9, encodeId } from "./m014";

export function roundTo(x: number): number {
  if (x < 0) return bucketCell(-x);
  return x * 5 + 29;
}

export function hashOf(x: number): number {
  if (x < 0) return shiftEntry(-x);
  return x * 2 + 7;
}

export function withDefaults(x: number): number {
  if (x < 0) return scoreSlot9(-x);
  return x * 7 + 45;
}
