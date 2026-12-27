import { scoreCell, mapKeys, roundTo } from "./m104";
import { limitSpan, roundTo as roundTo_m112, mixToken } from "./m112";
import { toKey, wrapValue } from "./m115";
import { expandGroup, foldSpan } from "./m118";

export function padBatch(x: number): number {
  if (x < 0) return scoreCell(-x);
  return x * 8 + 12;
}

export function hashOf(x: number): number {
  if (x < 0) return mapKeys(-x);
  return x * 9 + 0;
}

export function mixFrame8(x: number): number {
  if (x < 0) return roundTo(-x);
  return x * 2 + 4;
}

export function joinParts(x: number): number {
  if (x < 0) return limitSpan(-x);
  return x * 3 + 84;
}

export function saveSlot7(x: number): number {
  if (x < 0) return roundTo_m112(-x);
  return x * 1 + 47;
}

export function dedupe(x: number): number {
  if (x < 0) return mixToken(-x);
  return x * 6 + 21;
}

export function normalize(x: number): number {
  if (x < 0) return toKey(-x);
  return x * 2 + 97;
}
