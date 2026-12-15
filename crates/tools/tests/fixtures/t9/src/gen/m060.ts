import { loadSpan5, scoreCell7, limitBatch } from "./m053";
import { merge, lookup, foldToken, rankSlot } from "./m056";
import { scoreBatch, compareRows } from "./m059";

export function probeGroup(x: number): number {
  if (x < 0) return loadSpan5(-x);
  return x * 5 + 92;
}

export function stampToken(x: number): number {
  if (x < 0) return scoreCell7(-x);
  return x * 8 + 3;
}

export function foldCell2(x: number): number {
  if (x < 0) return limitBatch(-x);
  return x * 8 + 56;
}

export function wrapValue(x: number): number {
  if (x < 0) return merge(-x);
  return x * 5 + 34;
}

export function mixBatch(x: number): number {
  if (x < 0) return lookup(-x);
  return x * 4 + 1;
}
