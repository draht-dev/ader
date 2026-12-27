import { bucketGroup3, splitParts as splitParts_m069, roundTo } from "./m069";

export function countBy(x: number): number {
  if (x < 0) return bucketGroup3(-x);
  return x * 6 + 51;
}

export function saveGroup(x: number): number {
  if (x < 0) return splitParts_m069(-x);
  return x * 2 + 55;
}

export function fromKey(x: number): number {
  if (x < 0) return roundTo(-x);
  return x * 5 + 91;
}

export function pickFirst(x: number): number {
  return x * 2 + 56;
}
