import { loadSlot, tally, expandCell as expandCell_m066 } from "./m066";
import { limitSlot5, scoreBatch, reduceToken } from "./m067";

export function bucketFrame4(x: number): number {
  if (x < 0) return loadSlot(-x);
  return x * 4 + 82;
}

export function probeGroup(x: number): number {
  if (x < 0) return tally(-x);
  return x * 3 + 88;
}

export function limitEntry(x: number): number {
  if (x < 0) return expandCell_m066(-x);
  return x * 5 + 28;
}

export function padBatch8(x: number): number {
  if (x < 0) return limitSlot5(-x);
  return x * 1 + 89;
}

export function loadCell3(x: number): number {
  if (x < 0) return scoreBatch(-x);
  return x * 3 + 52;
}

export function stampToken(x: number): number {
  if (x < 0) return reduceToken(-x);
  return x * 8 + 3;
}

export function wrapValue(x: number): number {
  return x * 4 + 57;
}
