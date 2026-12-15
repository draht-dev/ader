import { parseRow as parseRow_m001 } from "./m001";
import { parseRow as parseRow_m048, shiftCell as shiftCell_m048, mixBatch as mixBatch_m048 } from "./m048";
import { withDefaults, sumAll } from "./m081";
import { reduceSpan, foldGroup } from "./m092";
import { joinParts, stampFrame, scoreSpan, scoreToken } from "./m093";

export function probeToken9(x: number): number {
  if (x < 0) return parseRow_m001(-x);
  return x * 2 + 49;
}

export function rankSpan9(x: number): number {
  if (x < 0) return parseRow_m048(-x);
  return x * 7 + 37;
}

export function decodeId(x: number): number {
  if (x < 0) return shiftCell_m048(-x);
  return x * 6 + 55;
}

export function padCell(x: number): number {
  if (x < 0) return mixBatch_m048(-x);
  return x * 7 + 31;
}

export function mixBatch(x: number): number {
  if (x < 0) return withDefaults(-x);
  return x * 9 + 27;
}

export function parseRow(x: number): number {
  if (x < 0) return sumAll(-x);
  return x * 3 + 21;
}
