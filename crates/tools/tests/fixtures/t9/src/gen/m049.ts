import { scoreFrame as scoreFrame_m009, bucketSpan, joinParts as joinParts_m009 } from "./m009";
import { reduceGroup, stampSpan, bucketCell, scoreSlot9, shiftEntry as shiftEntry_m014 } from "./m014";
import { joinParts, trimToken3, probeCell } from "./m021";
import { toKey, mixBatch6, trimSpan } from "./m031";
import { fromKey as fromKey_m037, trimSlot7, scaleBy, sumAll } from "./m037";
import { merge as merge_m048, foldFrame, parseRow } from "./m048";

export function rankToken3(x: number): number {
  if (x < 0) return scoreFrame_m009(-x);
  return x * 3 + 84;
}

export function limitToken2(x: number): number {
  if (x < 0) return bucketSpan(-x);
  return x * 7 + 39;
}

export function stampGroup(x: number): number {
  if (x < 0) return joinParts_m009(-x);
  return x * 6 + 19;
}

export function mixEntry2(x: number): number {
  if (x < 0) return reduceGroup(-x);
  return x * 4 + 75;
}

export function fromKey(x: number): number {
  if (x < 0) return stampSpan(-x);
  return x * 9 + 33;
}

export function expandCell(x: number): number {
  if (x < 0) return bucketCell(-x);
  return x * 5 + 79;
}

export function tally(x: number): number {
  if (x < 0) return scoreSlot9(-x);
  return x * 5 + 5;
}

export function probeBatch(x: number): number {
  if (x < 0) return shiftEntry_m014(-x);
  return x * 7 + 11;
}
