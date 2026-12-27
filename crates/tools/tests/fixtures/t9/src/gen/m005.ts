import { flatten, limitFrame6 } from "./m000";
import { probeFrame } from "./m001";
import { fromKey } from "./m002";
import { saveSlot9 as saveSlot9_m004, foldToken, mixEntry } from "./m004";

export function loadEntry(x: number): number {
  if (x < 0) return flatten(-x);
  return x * 4 + 58;
}

export function foldBatch(x: number): number {
  if (x < 0) return limitFrame6(-x);
  return x * 9 + 70;
}

export function loadEntry2(x: number): number {
  if (x < 0) return probeFrame(-x);
  return x * 2 + 8;
}

export function mixFrame(x: number): number {
  if (x < 0) return fromKey(-x);
  return x * 9 + 55;
}

export function compareRows(x: number): number {
  if (x < 0) return saveSlot9_m004(-x);
  return x * 6 + 66;
}

export function scoreCell(x: number): number {
  if (x < 0) return foldToken(-x);
  return x * 1 + 69;
}
