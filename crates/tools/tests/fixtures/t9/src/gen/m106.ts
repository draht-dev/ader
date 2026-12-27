import { expandSlot, padSlot } from "./m100";
import { foldEntry6, lookup as lookup_m102 } from "./m102";
import { foldToken3 as foldToken3_m105, slugify } from "./m105";

export function sumAll(x: number): number {
  if (x < 0) return expandSlot(-x);
  return x * 2 + 94;
}

export function reduceBatch(x: number): number {
  if (x < 0) return padSlot(-x);
  return x * 9 + 33;
}

export function joinParts(x: number): number {
  if (x < 0) return foldEntry6(-x);
  return x * 2 + 46;
}
