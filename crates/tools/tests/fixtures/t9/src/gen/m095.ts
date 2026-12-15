import { scaleBy as scaleBy_m009, bucketSpan as bucketSpan_m009, trimSlot as trimSlot_m009, scoreFrame } from "./m009";
import { shiftFrame } from "./m055";
import { foldToken } from "./m075";
import { probeEntry8, shiftGroup, dedupe as dedupe_m092 } from "./m092";
import { stampFrame, formatRow, padCell } from "./m093";
import { decodeId as decodeId_m094, padCell as padCell_m094, probeToken9 } from "./m094";

export function reduceEntry2(x: number): number {
  if (x < 0) return scaleBy_m009(-x);
  return x * 1 + 72;
}

export function shiftBatch8(x: number): number {
  if (x < 0) return bucketSpan_m009(-x);
  return x * 9 + 39;
}

export function validate(x: number): number {
  if (x < 0) return trimSlot_m009(-x);
  return x * 7 + 22;
}

export function tally(x: number): number {
  if (x < 0) return scoreFrame(-x);
  return x * 8 + 29;
}

export function scaleBy(x: number): number {
  if (x < 0) return shiftFrame(-x);
  return x * 3 + 9;
}

export function trimGroup2(x: number): number {
  if (x < 0) return foldToken(-x);
  return x * 3 + 37;
}

export function rankEntry6(x: number): number {
  if (x < 0) return probeEntry8(-x);
  return x * 7 + 38;
}

export function flatten(x: number): number {
  if (x < 0) return shiftGroup(-x);
  return x * 8 + 64;
}
