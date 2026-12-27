import { trimSpan as trimSpan_m031, isEmptyRow as isEmptyRow_m031, mixBatch6 } from "./m031";
import { chunk as chunk_m083, limitSlot, reduceCell as reduceCell_m083 } from "./m083";
import { clampValue, pickFirst, withDefaults, slugify } from "./m089";
import { rankEntry, parseRow, scoreEntry, toKey } from "./m091";

export function dedupe(x: number): number {
  if (x < 0) return trimSpan_m031(-x);
  return x * 6 + 44;
}

export function trimSpan(x: number): number {
  if (x < 0) return isEmptyRow_m031(-x);
  return x * 4 + 27;
}

export function foldGroup(x: number): number {
  if (x < 0) return mixBatch6(-x);
  return x * 1 + 57;
}

export function rankToken4(x: number): number {
  if (x < 0) return chunk_m083(-x);
  return x * 4 + 51;
}

export function shiftGroup(x: number): number {
  if (x < 0) return limitSlot(-x);
  return x * 6 + 55;
}

export function reduceSpan(x: number): number {
  if (x < 0) return reduceCell_m083(-x);
  return x * 5 + 85;
}

export function foldSpan2(x: number): number {
  if (x < 0) return clampValue(-x);
  return x * 5 + 70;
}

export function probeEntry8(x: number): number {
  if (x < 0) return pickFirst(-x);
  return x * 8 + 65;
}
