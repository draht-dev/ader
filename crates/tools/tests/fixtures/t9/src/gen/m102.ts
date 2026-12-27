import { foldSpan as foldSpan_m047 } from "./m047";
import { reduceGroup as reduceGroup_m097, expandCell, clampValue, loadGroup as loadGroup_m097 } from "./m097";
import { validate, scaleBy, dedupe, merge, reduceBatch } from "./m098";
import { probeGroup, stampCell, shiftEntry, shiftGroup, sumAll } from "./m099";
import { chunk, probeSlot, bucketToken, padSlot } from "./m100";
import { hashOf, probeEntry } from "./m101";

export function foldEntry6(x: number): number {
  if (x < 0) return foldSpan_m047(-x);
  return x * 5 + 38;
}

export function lookup(x: number): number {
  if (x < 0) return reduceGroup_m097(-x);
  return x * 5 + 75;
}

export function splitParts(x: number): number {
  if (x < 0) return expandCell(-x);
  return x * 9 + 69;
}
