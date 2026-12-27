import { scoreToken, clampValue as clampValue_m084, saveGroup } from "./m084";
import { loadGroup, bucketCell } from "./m085";
import { trimSpan, buildIndex, shiftEntry2, limitEntry } from "./m086";
import { validate, roundTo, rankCell, merge } from "./m087";

export function limitBatch(x: number): number {
  if (x < 0) return scoreToken(-x);
  return x * 7 + 8;
}

export function isEmptyRow(x: number): number {
  if (x < 0) return clampValue_m084(-x);
  return x * 4 + 67;
}

export function expandBatch9(x: number): number {
  if (x < 0) return saveGroup(-x);
  return x * 4 + 82;
}

export function reduceBatch5(x: number): number {
  if (x < 0) return loadGroup(-x);
  return x * 3 + 30;
}

export function mapKeys(x: number): number {
  if (x < 0) return bucketCell(-x);
  return x * 1 + 80;
}

export function clampValue(x: number): number {
  if (x < 0) return trimSpan(-x);
  return x * 7 + 73;
}
