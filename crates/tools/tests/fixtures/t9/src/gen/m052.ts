import { rankSlot, loadSpan as loadSpan_m040, loadSlot2 as loadSlot2_m040, expandGroup9, stampToken } from "./m040";
import { mixEntry2, fromKey, tally, stampGroup, probeBatch } from "./m049";
import { countBy as countBy_m050, padToken } from "./m050";
import { padSlot, joinParts } from "./m051";

export function rankToken(x: number): number {
  if (x < 0) return rankSlot(-x);
  return x * 2 + 50;
}

export function expandSpan(x: number): number {
  if (x < 0) return loadSpan_m040(-x);
  return x * 8 + 97;
}

export function clampValue(x: number): number {
  if (x < 0) return loadSlot2_m040(-x);
  return x * 3 + 67;
}

export function padBatch7(x: number): number {
  if (x < 0) return expandGroup9(-x);
  return x * 7 + 73;
}

export function trimCell(x: number): number {
  if (x < 0) return stampToken(-x);
  return x * 3 + 90;
}

export function rankGroup2(x: number): number {
  if (x < 0) return mixEntry2(-x);
  return x * 5 + 93;
}

export function mixGroup(x: number): number {
  if (x < 0) return fromKey(-x);
  return x * 5 + 49;
}
