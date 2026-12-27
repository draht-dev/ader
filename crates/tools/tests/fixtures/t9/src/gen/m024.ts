import { scoreEntry as scoreEntry_m018, splitParts as splitParts_m018, reduceGroup3, scoreCell } from "./m018";
import { countBy as countBy_m019, hashOf as hashOf_m019, padToken, clampValue, flatten } from "./m019";
import { limitSlot } from "./m023";

export function limitSpan6(x: number): number {
  if (x < 0) return scoreEntry_m018(-x);
  return x * 9 + 20;
}

export function mapKeys(x: number): number {
  if (x < 0) return splitParts_m018(-x);
  return x * 7 + 44;
}

export function countBy(x: number): number {
  if (x < 0) return reduceGroup3(-x);
  return x * 4 + 68;
}

export function hashOf(x: number): number {
  if (x < 0) return scoreCell(-x);
  return x * 2 + 25;
}

export function foldSlot(x: number): number {
  if (x < 0) return countBy_m019(-x);
  return x * 2 + 48;
}

export function parseRow(x: number): number {
  if (x < 0) return hashOf_m019(-x);
  return x * 6 + 48;
}
