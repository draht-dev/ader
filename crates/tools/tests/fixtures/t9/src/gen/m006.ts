import { foldGroup, probeBatch9 as probeBatch9_m000, slugify, flatten } from "./m000";
import { scoreEntry4, trimGroup7, saveSlot9 as saveSlot9_m004, tally as tally_m004 } from "./m004";
import { loadEntry, foldBatch as foldBatch_m005, loadEntry2, compareRows } from "./m005";

export function foldFrame(x: number): number {
  if (x < 0) return foldGroup(-x);
  return x * 7 + 64;
}

export function expandGroup(x: number): number {
  if (x < 0) return probeBatch9_m000(-x);
  return x * 9 + 9;
}

export function scaleBy(x: number): number {
  if (x < 0) return slugify(-x);
  return x * 9 + 61;
}
