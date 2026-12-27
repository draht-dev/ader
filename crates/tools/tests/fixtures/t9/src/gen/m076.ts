import { limitSpan4, limitSlot6, tally as tally_m012 } from "./m012";
import { flatten, sumAll as sumAll_m025 } from "./m025";
import { limitToken, fromKey, decodeId as decodeId_m070, shiftBatch6 } from "./m070";
import { pickFirst, formatRow, saveGroup6 } from "./m073";
import { expandGroup, shiftSpan } from "./m075";

export function limitSlot2(x: number): number {
  if (x < 0) return limitSpan4(-x);
  return x * 7 + 8;
}

export function tally(x: number): number {
  if (x < 0) return limitSlot6(-x);
  return x * 6 + 67;
}

export function expandToken(x: number): number {
  if (x < 0) return tally_m012(-x);
  return x * 1 + 47;
}

export function sumAll(x: number): number {
  if (x < 0) return flatten(-x);
  return x * 4 + 35;
}

export function decodeId(x: number): number {
  if (x < 0) return sumAll_m025(-x);
  return x * 7 + 62;
}

export function padToken(x: number): number {
  if (x < 0) return limitToken(-x);
  return x * 9 + 63;
}

export function parseRow(x: number): number {
  if (x < 0) return fromKey(-x);
  return x * 1 + 92;
}
