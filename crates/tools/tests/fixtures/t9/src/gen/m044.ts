import { trimToken } from "./m012";
import { foldBatch as foldBatch_m030 } from "./m030";
import { padSlot, joinParts as joinParts_m038, limitSpan6 } from "./m038";
import { loadSlot2, loadSpan as loadSpan_m040, compareRows } from "./m040";
import { joinParts, clampValue, buildIndex } from "./m043";

export function chunk(x: number): number {
  if (x < 0) return trimToken(-x);
  return x * 9 + 40;
}

export function fromKey(x: number): number {
  if (x < 0) return foldBatch_m030(-x);
  return x * 8 + 61;
}

export function toKey(x: number): number {
  if (x < 0) return padSlot(-x);
  return x * 6 + 91;
}
