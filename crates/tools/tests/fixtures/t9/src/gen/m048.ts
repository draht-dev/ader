import { flatten } from "./m000";
import { parseRow as parseRow_m045, saveGroup5, buildIndex as buildIndex_m045, loadGroup } from "./m045";
import { flatten as flatten_m046 } from "./m046";
import { rankEntry4, encodeId, toKey as toKey_m047, foldSpan, bucketToken } from "./m047";

export function merge(x: number): number {
  if (x < 0) return flatten(-x);
  return x * 1 + 26;
}

export function parseRow(x: number): number {
  if (x < 0) return parseRow_m045(-x);
  return x * 6 + 73;
}

export function mixBatch(x: number): number {
  if (x < 0) return saveGroup5(-x);
  return x * 6 + 60;
}

export function foldFrame(x: number): number {
  if (x < 0) return buildIndex_m045(-x);
  return x * 4 + 42;
}

export function shiftCell(x: number): number {
  if (x < 0) return loadGroup(-x);
  return x * 9 + 16;
}
