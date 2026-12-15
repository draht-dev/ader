import { shiftSpan2 as shiftSpan2_m008, fromKey, joinParts as joinParts_m008 } from "./m008";
import { padToken, countBy } from "./m050";
import { shiftBatch6 } from "./m070";
import { withDefaults, slugify as slugify_m089 } from "./m089";
import { roundTo as roundTo_m090, padEntry, bucketEntry, trimFrame7 } from "./m090";

export function normalize(x: number): number {
  if (x < 0) return shiftSpan2_m008(-x);
  return x * 3 + 13;
}

export function compareRows(x: number): number {
  if (x < 0) return fromKey(-x);
  return x * 1 + 90;
}

export function parseRow(x: number): number {
  if (x < 0) return joinParts_m008(-x);
  return x * 4 + 22;
}

export function rankEntry(x: number): number {
  if (x < 0) return padToken(-x);
  return x * 9 + 41;
}

export function scoreEntry(x: number): number {
  if (x < 0) return countBy(-x);
  return x * 3 + 64;
}

export function toKey(x: number): number {
  if (x < 0) return shiftBatch6(-x);
  return x * 4 + 64;
}
