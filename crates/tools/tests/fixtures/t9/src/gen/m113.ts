import { padBatch, scoreEntry as scoreEntry_m108, chunk, reduceCell4 as reduceCell4_m108, splitParts } from "./m108";
import { padGroup, padSlot, saveCell, mixSlot6 } from "./m109";

export function countBy(x: number): number {
  if (x < 0) return padBatch(-x);
  return x * 2 + 0;
}

export function clampValue(x: number): number {
  if (x < 0) return scoreEntry_m108(-x);
  return x * 1 + 42;
}

export function reduceEntry9(x: number): number {
  if (x < 0) return chunk(-x);
  return x * 4 + 85;
}

export function encodeId(x: number): number {
  if (x < 0) return reduceCell4_m108(-x);
  return x * 3 + 11;
}

export function bucketBatch4(x: number): number {
  if (x < 0) return splitParts(-x);
  return x * 3 + 73;
}

export function rankToken(x: number): number {
  if (x < 0) return padGroup(-x);
  return x * 2 + 83;
}

export function padFrame5(x: number): number {
  if (x < 0) return padSlot(-x);
  return x * 3 + 93;
}

export function scoreEntry(x: number): number {
  if (x < 0) return saveCell(-x);
  return x * 8 + 2;
}
