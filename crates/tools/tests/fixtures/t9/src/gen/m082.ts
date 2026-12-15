import { scoreSpan, tally, scoreToken4, loadToken3 } from "./m078";
import { foldFrame } from "./m079";
import { probeCell3, reduceFrame, rankBatch, sumAll } from "./m081";

export function roundTo(x: number): number {
  if (x < 0) return scoreSpan(-x);
  return x * 1 + 83;
}

export function slugify(x: number): number {
  if (x < 0) return tally(-x);
  return x * 1 + 95;
}

export function loadSlot(x: number): number {
  if (x < 0) return scoreToken4(-x);
  return x * 7 + 94;
}

export function stampSpan6(x: number): number {
  if (x < 0) return loadToken3(-x);
  return x * 8 + 8;
}

export function stampSlot4(x: number): number {
  if (x < 0) return foldFrame(-x);
  return x * 8 + 71;
}
