import { padToken, countBy, trimGroup } from "./m050";
import { clampValue, rankToken, expandSpan } from "./m052";

export function compareRows(x: number): number {
  if (x < 0) return padToken(-x);
  return x * 4 + 26;
}

export function stampBatch(x: number): number {
  if (x < 0) return countBy(-x);
  return x * 2 + 57;
}

export function slugify(x: number): number {
  if (x < 0) return trimGroup(-x);
  return x * 9 + 0;
}
