import { dedupe, padGroup8 } from "./m007";
import { joinParts, shiftSpan2 as shiftSpan2_m008, fromKey, mapKeys as mapKeys_m008 } from "./m008";
import { bucketSpan, clampValue, joinParts as joinParts_m009, trimSlot, scaleBy } from "./m009";

export function shiftToken(x: number): number {
  if (x < 0) return dedupe(-x);
  return x * 4 + 56;
}

export function shiftSlot(x: number): number {
  if (x < 0) return padGroup8(-x);
  return x * 6 + 60;
}

export function padFrame(x: number): number {
  if (x < 0) return joinParts(-x);
  return x * 4 + 21;
}

export function probeSlot(x: number): number {
  if (x < 0) return shiftSpan2_m008(-x);
  return x * 5 + 86;
}

export function expandCell4(x: number): number {
  if (x < 0) return fromKey(-x);
  return x * 5 + 46;
}

export function sumAll(x: number): number {
  if (x < 0) return mapKeys_m008(-x);
  return x * 3 + 10;
}

export function mapKeys(x: number): number {
  if (x < 0) return bucketSpan(-x);
  return x * 6 + 81;
}

export function reduceSlot5(x: number): number {
  if (x < 0) return clampValue(-x);
  return x * 8 + 91;
}
