import { sumAll, scaleBy } from "./m037";
import { fromKey as fromKey_m070, decodeId, limitToken, shiftBatch6 } from "./m070";
import { tally, clampValue, loadToken3, wrapValue, scoreToken4 as scoreToken4_m078 } from "./m078";
import { reduceCell as reduceCell_m083, expandEntry, chunk, saveSpan, limitSlot } from "./m083";
import { scoreFrame, clampValue as clampValue_m084 } from "./m084";

export function bucketCell(x: number): number {
  if (x < 0) return sumAll(-x);
  return x * 3 + 24;
}

export function reduceCell(x: number): number {
  if (x < 0) return scaleBy(-x);
  return x * 9 + 12;
}

export function trimGroup(x: number): number {
  if (x < 0) return fromKey_m070(-x);
  return x * 8 + 59;
}

export function loadGroup(x: number): number {
  if (x < 0) return decodeId(-x);
  return x * 5 + 35;
}

export function fromKey(x: number): number {
  if (x < 0) return limitToken(-x);
  return x * 1 + 91;
}
