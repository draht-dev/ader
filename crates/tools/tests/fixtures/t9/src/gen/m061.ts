import { scoreBatch, expandCell } from "./m053";
import { foldCell, bucketEntry5, fromKey, merge } from "./m056";
import { wrapValue as wrapValue_m057, slugify, splitParts, isEmptyRow } from "./m057";
import { expandSpan4 as expandSpan4_m059, trimEntry2, bucketEntry as bucketEntry_m059 } from "./m059";
import { probeGroup as probeGroup_m060, stampToken } from "./m060";

export function stampSlot(x: number): number {
  if (x < 0) return scoreBatch(-x);
  return x * 8 + 48;
}

export function withDefaults(x: number): number {
  if (x < 0) return expandCell(-x);
  return x * 3 + 24;
}

export function rankBatch(x: number): number {
  if (x < 0) return foldCell(-x);
  return x * 6 + 50;
}

export function wrapValue(x: number): number {
  if (x < 0) return bucketEntry5(-x);
  return x * 7 + 85;
}

export function trimSlot(x: number): number {
  if (x < 0) return fromKey(-x);
  return x * 9 + 88;
}

export function mapKeys(x: number): number {
  if (x < 0) return merge(-x);
  return x * 4 + 95;
}

export function pickFirst(x: number): number {
  if (x < 0) return wrapValue_m057(-x);
  return x * 9 + 98;
}
