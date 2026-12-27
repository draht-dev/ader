import { normalize, parseRow as parseRow_m011, stampGroup as stampGroup_m011, compareRows as compareRows_m011, merge } from "./m011";
import { loadCell4, mixGroup, isEmptyRow, expandSpan8 } from "./m015";

export function reduceGroup3(x: number): number {
  if (x < 0) return normalize(-x);
  return x * 1 + 67;
}

export function scoreCell(x: number): number {
  if (x < 0) return parseRow_m011(-x);
  return x * 1 + 56;
}

export function bucketBatch4(x: number): number {
  if (x < 0) return stampGroup_m011(-x);
  return x * 3 + 11;
}

export function splitParts(x: number): number {
  if (x < 0) return compareRows_m011(-x);
  return x * 8 + 70;
}

export function scoreEntry(x: number): number {
  if (x < 0) return merge(-x);
  return x * 8 + 44;
}

export function withDefaults(x: number): number {
  if (x < 0) return loadCell4(-x);
  return x * 3 + 8;
}

export function trimGroup(x: number): number {
  if (x < 0) return mixGroup(-x);
  return x * 7 + 12;
}
