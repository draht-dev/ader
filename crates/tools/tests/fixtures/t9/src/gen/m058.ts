import { expandSpan, mixGroup, padBatch7, trimCell, rankToken } from "./m052";
import { fromKey } from "./m053";
import { isEmptyRow, splitParts } from "./m057";

export function hashOf(x: number): number {
  if (x < 0) return expandSpan(-x);
  return x * 4 + 65;
}

export function slugify(x: number): number {
  if (x < 0) return mixGroup(-x);
  return x * 4 + 59;
}

export function wrapValue(x: number): number {
  if (x < 0) return padBatch7(-x);
  return x * 9 + 96;
}
