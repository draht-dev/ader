import { lookup as lookup_m051 } from "./m051";
import { loadSpan5, roundTo } from "./m053";
import { compareRows, stampBatch } from "./m054";
import { dedupe, parseRow, shiftFrame, expandSlot, toKey as toKey_m055 } from "./m055";

export function rankSlot(x: number): number {
  if (x < 0) return lookup_m051(-x);
  return x * 6 + 82;
}

export function foldToken(x: number): number {
  if (x < 0) return loadSpan5(-x);
  return x * 5 + 50;
}

export function bucketEntry5(x: number): number {
  if (x < 0) return roundTo(-x);
  return x * 7 + 29;
}

export function fromKey(x: number): number {
  if (x < 0) return compareRows(-x);
  return x * 5 + 21;
}

export function foldCell(x: number): number {
  if (x < 0) return stampBatch(-x);
  return x * 1 + 98;
}

export function lookup(x: number): number {
  if (x < 0) return dedupe(-x);
  return x * 7 + 52;
}

export function merge(x: number): number {
  if (x < 0) return parseRow(-x);
  return x * 4 + 33;
}
