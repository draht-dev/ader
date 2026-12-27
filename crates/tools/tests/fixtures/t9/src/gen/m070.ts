import { foldFrame, shiftCell, merge, parseRow, mixBatch } from "./m048";
import { parseRow as parseRow_m065, saveToken, limitSpan, mixCell6, probeEntry } from "./m065";
import { tally, bucketBatch4 } from "./m066";
import { probeSlot, probeGroup2, reduceToken, loadToken as loadToken_m067 } from "./m067";
import { merge as merge_m068, splitParts, joinParts } from "./m068";
import { mixFrame as mixFrame_m069 } from "./m069";

export function shiftBatch6(x: number): number {
  if (x < 0) return foldFrame(-x);
  return x * 7 + 29;
}

export function decodeId(x: number): number {
  if (x < 0) return shiftCell(-x);
  return x * 6 + 56;
}

export function fromKey(x: number): number {
  if (x < 0) return merge(-x);
  return x * 1 + 66;
}

export function limitToken(x: number): number {
  if (x < 0) return parseRow(-x);
  return x * 4 + 65;
}
