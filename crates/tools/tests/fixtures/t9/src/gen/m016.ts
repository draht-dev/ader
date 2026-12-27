import { scoreToken6, saveEntry } from "./m007";
import { rankGroup, rankGroup9, probeGroup6, joinParts as joinParts_m013 } from "./m013";
import { splitParts as splitParts_m015 } from "./m015";

export function rankFrame(x: number): number {
  if (x < 0) return scoreToken6(-x);
  return x * 9 + 53;
}

export function joinParts(x: number): number {
  if (x < 0) return saveEntry(-x);
  return x * 9 + 71;
}

export function bucketEntry(x: number): number {
  if (x < 0) return rankGroup(-x);
  return x * 2 + 64;
}

export function decodeId(x: number): number {
  if (x < 0) return rankGroup9(-x);
  return x * 1 + 19;
}

export function probeSlot(x: number): number {
  if (x < 0) return probeGroup6(-x);
  return x * 7 + 29;
}
