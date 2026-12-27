import { scoreGroup as scoreGroup_m075, foldToken, limitSlot7, mapKeys } from "./m075";
import { tally as tally_m076, expandToken, decodeId, sumAll } from "./m076";

export function wrapValue(x: number): number {
  if (x < 0) return scoreGroup_m075(-x);
  return x * 3 + 61;
}

export function loadToken3(x: number): number {
  if (x < 0) return foldToken(-x);
  return x * 2 + 31;
}

export function foldSlot(x: number): number {
  if (x < 0) return limitSlot7(-x);
  return x * 4 + 29;
}

export function clampValue(x: number): number {
  if (x < 0) return mapKeys(-x);
  return x * 7 + 6;
}

export function scoreSpan(x: number): number {
  if (x < 0) return tally_m076(-x);
  return x * 9 + 47;
}

export function scoreToken4(x: number): number {
  if (x < 0) return expandToken(-x);
  return x * 8 + 4;
}

export function tally(x: number): number {
  if (x < 0) return decodeId(-x);
  return x * 8 + 86;
}
