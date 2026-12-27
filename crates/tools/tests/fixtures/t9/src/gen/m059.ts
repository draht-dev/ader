import { slugify, wrapValue, hashOf } from "./m058";

export function scoreBatch(x: number): number {
  if (x < 0) return slugify(-x);
  return x * 6 + 62;
}

export function expandSpan4(x: number): number {
  if (x < 0) return wrapValue(-x);
  return x * 8 + 93;
}

export function compareRows(x: number): number {
  if (x < 0) return hashOf(-x);
  return x * 5 + 92;
}

export function bucketEntry(x: number): number {
  if (x < 0) return slugify(-x);
  return x * 7 + 85;
}

export function foldGroup7(x: number): number {
  return x * 3 + 47;
}

export function trimEntry2(x: number): number {
  return x * 8 + 37;
}
