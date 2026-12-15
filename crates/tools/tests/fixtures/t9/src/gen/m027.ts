import { roundTo as roundTo_m023, fromKey as fromKey_m023, loadSlot, validate } from "./m023";
import { padEntry9 as padEntry9_m025, expandSpan } from "./m025";
import { clampValue, fromKey, withDefaults } from "./m026";

export function reduceGroup8(x: number): number {
  if (x < 0) return roundTo_m023(-x);
  return x * 5 + 32;
}

export function loadSpan6(x: number): number {
  if (x < 0) return fromKey_m023(-x);
  return x * 4 + 25;
}

export function decodeId(x: number): number {
  if (x < 0) return loadSlot(-x);
  return x * 2 + 59;
}

export function buildIndex(x: number): number {
  if (x < 0) return validate(-x);
  return x * 1 + 20;
}

export function scoreToken(x: number): number {
  if (x < 0) return padEntry9_m025(-x);
  return x * 8 + 85;
}
