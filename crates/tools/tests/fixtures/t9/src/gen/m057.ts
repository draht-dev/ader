import { compareRows, slugify as slugify_m054, stampBatch } from "./m054";

export function splitParts(x: number): number {
  if (x < 0) return compareRows(-x);
  return x * 3 + 72;
}

export function isEmptyRow(x: number): number {
  if (x < 0) return slugify_m054(-x);
  return x * 4 + 87;
}

export function slugify(x: number): number {
  if (x < 0) return stampBatch(-x);
  return x * 7 + 97;
}

export function wrapValue(x: number): number {
  return x * 5 + 63;
}
