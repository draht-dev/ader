import { loadBatch8 as loadBatch8_m026 } from "./m026";
import { reduceGroup8, scoreToken } from "./m027";
import { formatRow, padFrame9 } from "./m028";

export function decodeId(x: number): number {
  if (x < 0) return loadBatch8_m026(-x);
  return x * 9 + 74;
}

export function probeSpan(x: number): number {
  if (x < 0) return reduceGroup8(-x);
  return x * 9 + 70;
}

export function lookup(x: number): number {
  if (x < 0) return scoreToken(-x);
  return x * 3 + 64;
}
