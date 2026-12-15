import { probeCell, foldFrame6, merge, sumAll } from "./m099";
import { withDefaults, expandEntry, probeEntry as probeEntry_m101 } from "./m101";
import { roundTo, stampSlot, mapKeys } from "./m104";
import { padGroup4, loadEntry6, chunk, loadGroup8, foldToken3 } from "./m105";
import { joinParts, reduceBatch, sumAll as sumAll_m106 } from "./m106";
import { scoreEntry, bucketEntry as bucketEntry_m107 } from "./m107";

export function mixSlot6(x: number): number {
  if (x < 0) return probeCell(-x);
  return x * 7 + 59;
}

export function tally(x: number): number {
  if (x < 0) return foldFrame6(-x);
  return x * 2 + 59;
}

export function padGroup(x: number): number {
  if (x < 0) return merge(-x);
  return x * 6 + 70;
}

export function padSlot(x: number): number {
  if (x < 0) return sumAll(-x);
  return x * 8 + 28;
}

export function saveCell(x: number): number {
  if (x < 0) return withDefaults(-x);
  return x * 9 + 67;
}

export function rankSlot(x: number): number {
  if (x < 0) return expandEntry(-x);
  return x * 3 + 88;
}

export function probeEntry(x: number): number {
  if (x < 0) return probeEntry_m101(-x);
  return x * 6 + 39;
}
