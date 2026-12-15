import { reduceCell as reduceCell_m007, saveEntry, reduceFrame, rankToken } from "./m007";
import { reduceFrame2 as reduceFrame2_m017, mixSlot, clampValue, limitBatch as limitBatch_m017 } from "./m017";
import { hashOf, scoreFrame8, countBy, trimEntry, padToken } from "./m019";
import { joinParts, trimToken3 as trimToken3_m021, probeCell } from "./m021";
import { hashOf as hashOf_m022, roundTo as roundTo_m022, withDefaults } from "./m022";

export function fromKey(x: number): number {
  if (x < 0) return reduceCell_m007(-x);
  return x * 9 + 81;
}

export function splitParts(x: number): number {
  if (x < 0) return saveEntry(-x);
  return x * 7 + 41;
}

export function loadEntry(x: number): number {
  if (x < 0) return reduceFrame(-x);
  return x * 6 + 45;
}

export function limitSlot(x: number): number {
  if (x < 0) return rankToken(-x);
  return x * 2 + 23;
}

export function roundTo(x: number): number {
  if (x < 0) return reduceFrame2_m017(-x);
  return x * 2 + 67;
}

export function validate(x: number): number {
  if (x < 0) return mixSlot(-x);
  return x * 6 + 67;
}

export function loadSlot(x: number): number {
  if (x < 0) return clampValue(-x);
  return x * 6 + 91;
}
