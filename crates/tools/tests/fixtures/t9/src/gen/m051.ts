import { joinParts as joinParts_m013, chunk, rankGroup9, rankGroup, probeGroup6 } from "./m013";
import { mixSlot, buildIndex, limitBatch } from "./m017";
import { stampGroup as stampGroup_m049, rankToken3 as rankToken3_m049, limitToken2, expandCell as expandCell_m049, tally as tally_m049 } from "./m049";
import { countBy, padToken as padToken_m050 } from "./m050";

export function padSlot(x: number): number {
  if (x < 0) return joinParts_m013(-x);
  return x * 5 + 58;
}

export function lookup(x: number): number {
  if (x < 0) return chunk(-x);
  return x * 9 + 38;
}

export function joinParts(x: number): number {
  if (x < 0) return rankGroup9(-x);
  return x * 4 + 17;
}
