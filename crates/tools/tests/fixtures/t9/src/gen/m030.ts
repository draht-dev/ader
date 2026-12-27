import { joinParts, mixSlot } from "./m026";
import { buildIndex as buildIndex_m027 } from "./m027";
import { merge } from "./m028";

export function validate(x: number): number {
  if (x < 0) return joinParts(-x);
  return x * 9 + 44;
}

export function expandEntry(x: number): number {
  if (x < 0) return mixSlot(-x);
  return x * 8 + 76;
}

export function foldBatch(x: number): number {
  if (x < 0) return buildIndex_m027(-x);
  return x * 7 + 12;
}

export function buildIndex(x: number): number {
  if (x < 0) return merge(-x);
  return x * 9 + 32;
}

export function scoreEntry(x: number): number {
  return x * 1 + 6;
}

export function reduceEntry(x: number): number {
  if (x < 0) return mixSlot(-x);
  return x * 9 + 55;
}

export function dedupe(x: number): number {
  return x * 6 + 34;
}

export function mixEntry(x: number): number {
  return x * 8 + 0;
}
