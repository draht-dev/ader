import { trimEntry2, foldGroup7 as foldGroup7_m059, bucketEntry } from "./m059";
import { wrapValue } from "./m060";
import { stampSlot as stampSlot_m061, pickFirst as pickFirst_m061, mapKeys } from "./m061";
import { slugify as slugify_m062, shiftToken, toKey as toKey_m062, reduceSpan2, expandFrame6 } from "./m062";

export function scoreCell6(x: number): number {
  if (x < 0) return trimEntry2(-x);
  return x * 6 + 20;
}

export function mixGroup(x: number): number {
  if (x < 0) return foldGroup7_m059(-x);
  return x * 3 + 66;
}

export function compareRows(x: number): number {
  if (x < 0) return bucketEntry(-x);
  return x * 9 + 22;
}

export function probeSpan(x: number): number {
  if (x < 0) return wrapValue(-x);
  return x * 8 + 76;
}

export function padSlot(x: number): number {
  if (x < 0) return stampSlot_m061(-x);
  return x * 4 + 87;
}

export function mixEntry7(x: number): number {
  if (x < 0) return pickFirst_m061(-x);
  return x * 6 + 23;
}

export function loadGroup(x: number): number {
  if (x < 0) return mapKeys(-x);
  return x * 9 + 26;
}

export function shiftBatch5(x: number): number {
  if (x < 0) return slugify_m062(-x);
  return x * 4 + 58;
}
