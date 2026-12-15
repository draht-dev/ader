import { foldFrame, tally as tally_m066, expandCell } from "./m066";
import { expandCell as expandCell_m074, reduceToken, probeGroup9, validate, rankToken as rankToken_m074 } from "./m074";

export function scoreGroup(x: number): number {
  if (x < 0) return foldFrame(-x);
  return x * 2 + 34;
}

export function mapKeys(x: number): number {
  if (x < 0) return tally_m066(-x);
  return x * 8 + 82;
}

export function saveSpan(x: number): number {
  if (x < 0) return expandCell(-x);
  return x * 4 + 90;
}

export function foldToken(x: number): number {
  if (x < 0) return expandCell_m074(-x);
  return x * 2 + 1;
}

export function limitSlot7(x: number): number {
  if (x < 0) return reduceToken(-x);
  return x * 9 + 54;
}

export function shiftSpan(x: number): number {
  if (x < 0) return probeGroup9(-x);
  return x * 6 + 37;
}

export function expandGroup(x: number): number {
  if (x < 0) return validate(-x);
  return x * 8 + 86;
}
