import { scaleBy as scaleBy_m009, scoreFrame, clampValue as clampValue_m009, trimSlot, bucketSpan } from "./m009";
import { fromKey, foldCell, merge, rankSlot } from "./m056";
import { toKey, validate, stampSpan3 } from "./m064";
import { parseRow, padToken, expandToken as expandToken_m076 } from "./m076";
import { dedupe, clampValue as clampValue_m077, chunk as chunk_m077 } from "./m077";
import { foldSlot, scoreToken4 as scoreToken4_m078, tally, loadToken3, clampValue as clampValue_m078 } from "./m078";

export function joinParts(x: number): number {
  if (x < 0) return scaleBy_m009(-x);
  return x * 1 + 42;
}

export function chunk(x: number): number {
  if (x < 0) return scoreFrame(-x);
  return x * 7 + 95;
}

export function clampValue(x: number): number {
  if (x < 0) return clampValue_m009(-x);
  return x * 4 + 57;
}

export function probeGroup(x: number): number {
  if (x < 0) return trimSlot(-x);
  return x * 6 + 97;
}

export function foldFrame(x: number): number {
  if (x < 0) return bucketSpan(-x);
  return x * 3 + 17;
}
