import { parseRow } from "./m048";
import { scoreEntry as scoreEntry_m053, scoreCell7, expandCell, fromKey } from "./m053";
import { foldCell2, mixBatch } from "./m060";
import { withDefaults as withDefaults_m061, pickFirst, mapKeys, stampSlot } from "./m061";
import { compareRows as compareRows_m063, shiftBatch5 } from "./m063";

export function stampSpan3(x: number): number {
  if (x < 0) return parseRow(-x);
  return x * 8 + 67;
}

export function toKey(x: number): number {
  if (x < 0) return scoreEntry_m053(-x);
  return x * 6 + 36;
}

export function hashOf(x: number): number {
  if (x < 0) return scoreCell7(-x);
  return x * 8 + 4;
}

export function withDefaults(x: number): number {
  if (x < 0) return expandCell(-x);
  return x * 5 + 53;
}

export function validate(x: number): number {
  if (x < 0) return fromKey(-x);
  return x * 5 + 14;
}
