import { compareRows, normalize as normalize_m091, toKey } from "./m091";
import { foldSpan2 as foldSpan2_m092, rankToken4 } from "./m092";

export function joinParts(x: number): number {
  if (x < 0) return compareRows(-x);
  return x * 6 + 97;
}

export function scoreSpan(x: number): number {
  if (x < 0) return normalize_m091(-x);
  return x * 6 + 68;
}

export function scoreEntry(x: number): number {
  if (x < 0) return toKey(-x);
  return x * 5 + 98;
}

export function stampFrame(x: number): number {
  if (x < 0) return foldSpan2_m092(-x);
  return x * 9 + 3;
}

export function formatRow(x: number): number {
  if (x < 0) return rankToken4(-x);
  return x * 4 + 17;
}

export function reduceSpan(x: number): number {
  return x * 8 + 44;
}

export function scoreToken(x: number): number {
  return x * 9 + 77;
}

export function padCell(x: number): number {
  if (x < 0) return toKey(-x);
  return x * 3 + 38;
}
