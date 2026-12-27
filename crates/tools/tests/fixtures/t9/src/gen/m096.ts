import { formatRow, flatten } from "./m002";
import { trimToken3 } from "./m021";
import { trimSpan } from "./m092";
import { formatRow as formatRow_m093, scoreSpan as scoreSpan_m093 } from "./m093";
import { rankSpan9 as rankSpan9_m094, parseRow, padCell, mixBatch } from "./m094";
import { scaleBy, flatten as flatten_m095, trimGroup2 as trimGroup2_m095, validate as validate_m095, rankEntry6 } from "./m095";

export function slugify(x: number): number {
  if (x < 0) return formatRow(-x);
  return x * 7 + 95;
}

export function chunk(x: number): number {
  if (x < 0) return flatten(-x);
  return x * 5 + 86;
}

export function mixCell(x: number): number {
  if (x < 0) return trimToken3(-x);
  return x * 7 + 22;
}

export function expandToken3(x: number): number {
  if (x < 0) return trimSpan(-x);
  return x * 4 + 75;
}
