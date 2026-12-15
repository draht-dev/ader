import { scoreCell } from "./m005";
import { reduceCell } from "./m007";
import { shiftEntry, bucketCell, encodeId, scoreSlot9, stampSpan } from "./m014";
import { toKey as toKey_m032, saveCell, loadToken3 } from "./m032";
import { parseRow, bucketBatch, buildIndex as buildIndex_m045, dedupe } from "./m045";

export function expandSlot(x: number): number {
  if (x < 0) return scoreCell(-x);
  return x * 5 + 15;
}

export function shiftToken(x: number): number {
  if (x < 0) return reduceCell(-x);
  return x * 6 + 60;
}

export function flatten(x: number): number {
  if (x < 0) return shiftEntry(-x);
  return x * 7 + 96;
}
