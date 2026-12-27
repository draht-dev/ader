import { withDefaults, expandSlot, clampValue } from "./m026";
import { normalize, mixCell, pickFirst as pickFirst_m034 } from "./m034";
import { limitSpan6, joinParts, scoreSpan5 as scoreSpan5_m038, padSlot } from "./m038";
import { shiftCell, merge as merge_m048, foldFrame, mixBatch, parseRow } from "./m048";
import { tally, probeBatch } from "./m049";

export function padToken(x: number): number {
  if (x < 0) return withDefaults(-x);
  return x * 7 + 70;
}

export function trimGroup(x: number): number {
  if (x < 0) return expandSlot(-x);
  return x * 4 + 55;
}

export function countBy(x: number): number {
  if (x < 0) return clampValue(-x);
  return x * 1 + 27;
}
