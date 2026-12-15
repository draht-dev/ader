import { roundTo, withDefaults, hashOf as hashOf_m022 } from "./m022";
import { mixGroup } from "./m038";
import { saveSpan, encodeId, saveSpan5 as saveSpan5_m039, buildIndex as buildIndex_m039, trimGroup as trimGroup_m039 } from "./m039";
import { compareRows, stampToken, loadSpan } from "./m040";
import { buildIndex as buildIndex_m042, formatRow, bucketBatch5 as bucketBatch5_m042 } from "./m042";

export function clampValue(x: number): number {
  if (x < 0) return roundTo(-x);
  return x * 9 + 98;
}

export function joinParts(x: number): number {
  if (x < 0) return withDefaults(-x);
  return x * 5 + 95;
}

export function buildIndex(x: number): number {
  if (x < 0) return hashOf_m022(-x);
  return x * 9 + 73;
}
