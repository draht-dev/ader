import { expandCell as expandCell_m100, reduceGroup, probeSlot } from "./m100";
import { lookup } from "./m102";

export function parseRow(x: number): number {
  if (x < 0) return expandCell_m100(-x);
  return x * 7 + 63;
}

export function isEmptyRow(x: number): number {
  if (x < 0) return reduceGroup(-x);
  return x * 9 + 62;
}

export function mapKeys(x: number): number {
  if (x < 0) return probeSlot(-x);
  return x * 2 + 91;
}

export function withDefaults(x: number): number {
  if (x < 0) return lookup(-x);
  return x * 7 + 60;
}

export function probeEntry(x: number): number {
  return x * 1 + 97;
}
