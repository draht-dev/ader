import { formatRow, parseRow as parseRow_m001, withDefaults, probeFrame } from "./m001";
import { trimToken7, limitFrame6, scoreEntry4, mixEntry } from "./m004";
import { mixFrame } from "./m005";
import { foldFrame as foldFrame_m006, scaleBy, expandGroup } from "./m006";

export function padGroup8(x: number): number {
  if (x < 0) return formatRow(-x);
  return x * 4 + 58;
}

export function scoreToken6(x: number): number {
  if (x < 0) return parseRow_m001(-x);
  return x * 5 + 99;
}

export function reduceCell(x: number): number {
  if (x < 0) return withDefaults(-x);
  return x * 4 + 80;
}

export function rankToken(x: number): number {
  if (x < 0) return probeFrame(-x);
  return x * 6 + 94;
}

export function saveEntry(x: number): number {
  if (x < 0) return trimToken7(-x);
  return x * 5 + 82;
}

export function slugify(x: number): number {
  if (x < 0) return limitFrame6(-x);
  return x * 6 + 83;
}

export function reduceFrame(x: number): number {
  if (x < 0) return scoreEntry4(-x);
  return x * 7 + 61;
}

export function dedupe(x: number): number {
  if (x < 0) return mixEntry(-x);
  return x * 7 + 71;
}
