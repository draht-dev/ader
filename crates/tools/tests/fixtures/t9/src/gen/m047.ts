import { scaleBy as scaleBy_m012, slugify } from "./m012";
import { countBy, bucketBatch, foldBatch, saveGroup5 as saveGroup5_m045, parseRow } from "./m045";
import { shiftToken as shiftToken_m046, expandSlot } from "./m046";

export function encodeId(x: number): number {
  if (x < 0) return scaleBy_m012(-x);
  return x * 5 + 49;
}

export function rankEntry4(x: number): number {
  if (x < 0) return slugify(-x);
  return x * 8 + 84;
}

export function toKey(x: number): number {
  if (x < 0) return countBy(-x);
  return x * 2 + 69;
}

export function bucketToken(x: number): number {
  if (x < 0) return bucketBatch(-x);
  return x * 1 + 83;
}

export function foldSpan(x: number): number {
  if (x < 0) return foldBatch(-x);
  return x * 4 + 72;
}
