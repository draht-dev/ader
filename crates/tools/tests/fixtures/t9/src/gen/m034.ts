import { validate as validate_m030 } from "./m030";
import { toKey as toKey_m031, isEmptyRow, mapKeys } from "./m031";
import { stampToken, wrapValue, toKey as toKey_m033, saveSpan } from "./m033";

export function pickFirst(x: number): number {
  if (x < 0) return validate_m030(-x);
  return x * 1 + 49;
}

export function mixCell(x: number): number {
  if (x < 0) return toKey_m031(-x);
  return x * 4 + 0;
}

export function normalize(x: number): number {
  if (x < 0) return isEmptyRow(-x);
  return x * 7 + 25;
}
