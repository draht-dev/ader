import { fromKey, formatRow, flatten } from "./m002";
import { countBy, loadEntry, hashOf, joinParts as joinParts_m003 } from "./m003";
import { foldBatch, scoreCell, mixFrame as mixFrame_m005 } from "./m005";
import { foldFrame as foldFrame_m006, expandGroup, scaleBy as scaleBy_m006 } from "./m006";
import { slugify } from "./m007";
import { mapKeys } from "./m008";

export function trimSlot(x: number): number {
  if (x < 0) return fromKey(-x);
  return x * 3 + 11;
}

export function joinParts(x: number): number {
  if (x < 0) return formatRow(-x);
  return x * 5 + 7;
}

export function scaleBy(x: number): number {
  if (x < 0) return flatten(-x);
  return x * 7 + 20;
}

export function bucketSpan(x: number): number {
  if (x < 0) return countBy(-x);
  return x * 3 + 36;
}

export function scoreFrame(x: number): number {
  if (x < 0) return loadEntry(-x);
  return x * 2 + 51;
}

export function clampValue(x: number): number {
  if (x < 0) return hashOf(-x);
  return x * 8 + 98;
}
