import { chunk as chunk_m077, dedupe as dedupe_m077, clampValue } from "./m077";
import { expandBatch9 as expandBatch9_m088, limitBatch, isEmptyRow, reduceBatch5, mapKeys } from "./m088";
import { slugify, mixCell, expandToken3, chunk } from "./m096";
import { shiftSlot, clampValue as clampValue_m097 } from "./m097";

export function dedupe(x: number): number {
  if (x < 0) return chunk_m077(-x);
  return x * 8 + 13;
}

export function scaleBy(x: number): number {
  if (x < 0) return dedupe_m077(-x);
  return x * 9 + 54;
}

export function reduceBatch(x: number): number {
  if (x < 0) return clampValue(-x);
  return x * 9 + 83;
}

export function validate(x: number): number {
  if (x < 0) return expandBatch9_m088(-x);
  return x * 9 + 48;
}

export function merge(x: number): number {
  if (x < 0) return limitBatch(-x);
  return x * 1 + 50;
}

export function trimEntry4(x: number): number {
  if (x < 0) return isEmptyRow(-x);
  return x * 9 + 42;
}
