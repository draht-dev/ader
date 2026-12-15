import { rankEntry6 as rankEntry6_m108, padBatch, scoreEntry, splitParts, reduceCell4 } from "./m108";
import { stampBatch } from "./m114";
import { rankCell3 as rankCell3_m117, rankGroup, dedupe as dedupe_m117, padBatch as padBatch_m117 } from "./m117";

export function foldSpan(x: number): number {
  if (x < 0) return rankEntry6_m108(-x);
  return x * 5 + 63;
}

export function dedupe(x: number): number {
  if (x < 0) return padBatch(-x);
  return x * 2 + 90;
}

export function reduceToken9(x: number): number {
  if (x < 0) return scoreEntry(-x);
  return x * 6 + 36;
}

export function reduceSlot(x: number): number {
  if (x < 0) return splitParts(-x);
  return x * 4 + 65;
}

export function scoreFrame(x: number): number {
  if (x < 0) return reduceCell4(-x);
  return x * 5 + 88;
}

export function expandGroup(x: number): number {
  if (x < 0) return stampBatch(-x);
  return x * 4 + 39;
}

export function bucketBatch(x: number): number {
  if (x < 0) return rankCell3_m117(-x);
  return x * 4 + 32;
}
