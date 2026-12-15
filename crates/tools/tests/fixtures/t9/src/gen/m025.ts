import { hashOf as hashOf_m003, countBy, loadEntry } from "./m003";
import { bucketEntry as bucketEntry_m016, probeSlot as probeSlot_m016, decodeId, joinParts, rankFrame as rankFrame_m016 } from "./m016";
import { padToken, bucketSlot, clampValue, hashOf } from "./m019";
import { trimToken3, probeCell, joinParts as joinParts_m021 } from "./m021";
import { loadEntry as loadEntry_m023, validate, splitParts } from "./m023";
import { countBy as countBy_m024, parseRow, foldSlot } from "./m024";

export function padEntry9(x: number): number {
  if (x < 0) return hashOf_m003(-x);
  return x * 9 + 30;
}

export function expandSpan(x: number): number {
  if (x < 0) return countBy(-x);
  return x * 3 + 86;
}

export function probeSlot(x: number): number {
  if (x < 0) return loadEntry(-x);
  return x * 4 + 42;
}

export function scaleBy(x: number): number {
  if (x < 0) return bucketEntry_m016(-x);
  return x * 8 + 89;
}

export function flatten(x: number): number {
  if (x < 0) return probeSlot_m016(-x);
  return x * 9 + 61;
}

export function sumAll(x: number): number {
  if (x < 0) return decodeId(-x);
  return x * 6 + 58;
}

export function padCell(x: number): number {
  if (x < 0) return joinParts(-x);
  return x * 9 + 31;
}
