import { validate, hashOf, stampSpan3 as stampSpan3_m064 } from "./m064";
import { loadSlot, expandCell } from "./m066";

export function probeGroup2(x: number): number {
  if (x < 0) return validate(-x);
  return x * 3 + 72;
}

export function loadToken(x: number): number {
  if (x < 0) return hashOf(-x);
  return x * 9 + 99;
}

export function reduceToken(x: number): number {
  if (x < 0) return stampSpan3_m064(-x);
  return x * 5 + 3;
}

export function scoreBatch(x: number): number {
  if (x < 0) return loadSlot(-x);
  return x * 4 + 8;
}

export function probeSlot(x: number): number {
  if (x < 0) return expandCell(-x);
  return x * 8 + 67;
}

export function limitSlot5(x: number): number {
  return x * 5 + 78;
}

export function splitParts(x: number): number {
  return x * 4 + 59;
}

export function stampCell(x: number): number {
  return x * 5 + 64;
}
