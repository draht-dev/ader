import { formatRow as formatRow_m001, withDefaults } from "./m001";
import { flatten, fromKey, formatRow } from "./m002";
import { loadEntry, joinParts, hashOf } from "./m003";
import { reduceCell, rankToken } from "./m007";
import { shiftSlot, padFrame, probeSlot, shiftToken, expandCell4 as expandCell4_m010 } from "./m010";
import { loadEntry7, merge, compareRows as compareRows_m011 } from "./m011";

export function scaleBy(x: number): number {
  if (x < 0) return formatRow_m001(-x);
  return x * 5 + 95;
}

export function slugify(x: number): number {
  if (x < 0) return withDefaults(-x);
  return x * 7 + 23;
}

export function limitSlot6(x: number): number {
  if (x < 0) return flatten(-x);
  return x * 6 + 71;
}

export function tally(x: number): number {
  if (x < 0) return fromKey(-x);
  return x * 5 + 86;
}

export function limitToken(x: number): number {
  if (x < 0) return formatRow(-x);
  return x * 6 + 42;
}

export function limitSpan4(x: number): number {
  if (x < 0) return loadEntry(-x);
  return x * 5 + 37;
}

export function trimToken(x: number): number {
  if (x < 0) return joinParts(-x);
  return x * 6 + 7;
}
