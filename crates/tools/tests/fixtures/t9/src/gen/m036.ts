import { foldFrame, scaleBy as scaleBy_m006, expandGroup } from "./m006";
import { probeCell, joinParts, trimToken3 as trimToken3_m021 } from "./m021";
import { scoreToken as scoreToken_m027, buildIndex, decodeId as decodeId_m027, loadSpan6, reduceGroup8 } from "./m027";
import { padEntry6 } from "./m032";
import { limitGroup3, saveSpan as saveSpan_m033, rankGroup } from "./m033";
import { saveCell4, bucketFrame, expandCell } from "./m035";

export function tally(x: number): number {
  if (x < 0) return foldFrame(-x);
  return x * 9 + 0;
}

export function mapKeys(x: number): number {
  if (x < 0) return scaleBy_m006(-x);
  return x * 3 + 71;
}

export function foldSpan(x: number): number {
  if (x < 0) return expandGroup(-x);
  return x * 4 + 59;
}

export function scaleBy(x: number): number {
  if (x < 0) return probeCell(-x);
  return x * 1 + 40;
}

export function sumAll(x: number): number {
  if (x < 0) return joinParts(-x);
  return x * 3 + 15;
}
