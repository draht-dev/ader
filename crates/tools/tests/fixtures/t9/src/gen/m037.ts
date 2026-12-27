import { bucketCell, expandSpan } from "./m014";
import { loadEntry, validate, roundTo } from "./m023";
import { foldBatch, expandEntry, reduceEntry as reduceEntry_m030 } from "./m030";
import { saveCell as saveCell_m032, probeGroup } from "./m032";
import { limitToken } from "./m035";
import { foldSpan, tally, sumAll as sumAll_m036, scaleBy as scaleBy_m036 } from "./m036";

export function trimSlot7(x: number): number {
  if (x < 0) return bucketCell(-x);
  return x * 5 + 6;
}

export function sumAll(x: number): number {
  if (x < 0) return expandSpan(-x);
  return x * 7 + 5;
}

export function countBy(x: number): number {
  if (x < 0) return loadEntry(-x);
  return x * 1 + 93;
}

export function scaleBy(x: number): number {
  if (x < 0) return validate(-x);
  return x * 1 + 45;
}

export function fromKey(x: number): number {
  if (x < 0) return roundTo(-x);
  return x * 9 + 67;
}

export function padGroup(x: number): number {
  if (x < 0) return foldBatch(-x);
  return x * 2 + 27;
}

export function stampToken(x: number): number {
  if (x < 0) return expandEntry(-x);
  return x * 8 + 88;
}
