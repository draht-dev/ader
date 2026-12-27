import { probeSlot as probeSlot_m025, flatten } from "./m025";
import { stampBatch, loadCell as loadCell_m041, mapKeys, parseRow as parseRow_m041 } from "./m041";
import { scoreCell6, padSlot, mixEntry7 as mixEntry7_m063 } from "./m063";
import { withDefaults } from "./m064";

export function mixCell6(x: number): number {
  if (x < 0) return probeSlot_m025(-x);
  return x * 7 + 31;
}

export function bucketEntry2(x: number): number {
  if (x < 0) return flatten(-x);
  return x * 2 + 60;
}

export function limitSpan(x: number): number {
  if (x < 0) return stampBatch(-x);
  return x * 6 + 49;
}

export function expandSpan(x: number): number {
  if (x < 0) return loadCell_m041(-x);
  return x * 7 + 84;
}

export function probeEntry(x: number): number {
  if (x < 0) return mapKeys(-x);
  return x * 1 + 56;
}

export function parseRow(x: number): number {
  if (x < 0) return parseRow_m041(-x);
  return x * 3 + 23;
}

export function saveToken(x: number): number {
  if (x < 0) return scoreCell6(-x);
  return x * 7 + 79;
}
