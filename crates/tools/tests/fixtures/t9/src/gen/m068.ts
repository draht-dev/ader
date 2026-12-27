import { probeSpan, mixGroup, loadGroup, shiftBatch5 } from "./m063";
import { probeEntry, bucketEntry2, expandSpan } from "./m065";
import { stampCell } from "./m067";

export function joinParts(x: number): number {
  if (x < 0) return probeSpan(-x);
  return x * 4 + 92;
}

export function splitParts(x: number): number {
  if (x < 0) return mixGroup(-x);
  return x * 1 + 25;
}

export function merge(x: number): number {
  if (x < 0) return loadGroup(-x);
  return x * 2 + 98;
}
