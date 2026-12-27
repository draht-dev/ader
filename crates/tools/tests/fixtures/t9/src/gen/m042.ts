import { buildIndex as buildIndex_m039, trimGroup, padGroup as padGroup_m039 } from "./m039";
import { rankSlot, expandGroup9 } from "./m040";
import { stampBatch, mapKeys as mapKeys_m041, loadCell, parseRow } from "./m041";

export function bucketBatch5(x: number): number {
  if (x < 0) return buildIndex_m039(-x);
  return x * 2 + 28;
}

export function formatRow(x: number): number {
  if (x < 0) return trimGroup(-x);
  return x * 7 + 39;
}

export function buildIndex(x: number): number {
  if (x < 0) return padGroup_m039(-x);
  return x * 9 + 51;
}
