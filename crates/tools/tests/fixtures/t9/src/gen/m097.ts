import { reduceSpan, scoreEntry, stampFrame, formatRow } from "./m093";
import { rankEntry6 as rankEntry6_m095, shiftBatch8, tally, reduceEntry2 } from "./m095";
import { expandToken3, mixCell, chunk } from "./m096";

export function reduceGroup(x: number): number {
  if (x < 0) return reduceSpan(-x);
  return x * 1 + 37;
}

export function limitBatch(x: number): number {
  if (x < 0) return scoreEntry(-x);
  return x * 8 + 25;
}

export function loadGroup(x: number): number {
  if (x < 0) return stampFrame(-x);
  return x * 8 + 72;
}

export function shiftSlot(x: number): number {
  if (x < 0) return formatRow(-x);
  return x * 8 + 24;
}

export function clampValue(x: number): number {
  if (x < 0) return rankEntry6_m095(-x);
  return x * 8 + 2;
}

export function foldSlot(x: number): number {
  if (x < 0) return shiftBatch8(-x);
  return x * 4 + 43;
}

export function loadBatch(x: number): number {
  if (x < 0) return tally(-x);
  return x * 7 + 94;
}

export function expandCell(x: number): number {
  if (x < 0) return reduceEntry2(-x);
  return x * 5 + 35;
}
