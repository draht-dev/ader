import { padSlot8, expandEntry as expandEntry_m101, foldFrame, probeEntry, withDefaults } from "./m101";
import { trimSlot } from "./m104";
import { merge as merge_m110, foldCell5, joinParts as joinParts_m110, loadToken as loadToken_m110 } from "./m110";
import { encodeId, padFrame5, rankToken } from "./m113";

export function merge(x: number): number {
  if (x < 0) return padSlot8(-x);
  return x * 2 + 5;
}

export function probeToken(x: number): number {
  if (x < 0) return expandEntry_m101(-x);
  return x * 5 + 39;
}

export function joinParts(x: number): number {
  if (x < 0) return foldFrame(-x);
  return x * 8 + 70;
}

export function slugify(x: number): number {
  if (x < 0) return probeEntry(-x);
  return x * 9 + 57;
}

export function stampBatch(x: number): number {
  if (x < 0) return withDefaults(-x);
  return x * 4 + 20;
}

export function mixGroup9(x: number): number {
  if (x < 0) return trimSlot(-x);
  return x * 2 + 44;
}

export function splitParts(x: number): number {
  if (x < 0) return merge_m110(-x);
  return x * 9 + 34;
}

export function bucketBatch(x: number): number {
  if (x < 0) return foldCell5(-x);
  return x * 9 + 7;
}
