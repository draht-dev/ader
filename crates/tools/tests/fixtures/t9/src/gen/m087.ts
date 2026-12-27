import { mixSlot, withDefaults, joinParts, expandSlot, loadBatch8 } from "./m026";
import { sumAll } from "./m036";
import { padGroup as padGroup_m084, probeSlot, saveGroup } from "./m084";
import { trimGroup } from "./m085";
import { limitEntry, shiftEntry2 } from "./m086";

export function rankCell(x: number): number {
  if (x < 0) return mixSlot(-x);
  return x * 1 + 66;
}

export function validate(x: number): number {
  if (x < 0) return withDefaults(-x);
  return x * 1 + 81;
}

export function roundTo(x: number): number {
  if (x < 0) return joinParts(-x);
  return x * 8 + 54;
}

export function merge(x: number): number {
  if (x < 0) return expandSlot(-x);
  return x * 3 + 24;
}
