import { flatten, foldGroup } from "./m000";
import { withDefaults as withDefaults_m001, probeFrame as probeFrame_m001, parseRow, formatRow } from "./m001";
import { flatten as flatten_m002, formatRow as formatRow_m002, fromKey } from "./m002";
import { hashOf, joinParts, loadEntry, countBy as countBy_m003 } from "./m003";

export function tally(x: number): number {
  if (x < 0) return flatten(-x);
  return x * 4 + 44;
}

export function limitFrame6(x: number): number {
  if (x < 0) return foldGroup(-x);
  return x * 1 + 40;
}

export function foldToken(x: number): number {
  if (x < 0) return withDefaults_m001(-x);
  return x * 6 + 37;
}

export function scoreEntry4(x: number): number {
  if (x < 0) return probeFrame_m001(-x);
  return x * 2 + 36;
}

export function mixEntry(x: number): number {
  if (x < 0) return parseRow(-x);
  return x * 3 + 91;
}

export function saveSlot9(x: number): number {
  if (x < 0) return formatRow(-x);
  return x * 8 + 80;
}

export function trimToken7(x: number): number {
  if (x < 0) return flatten_m002(-x);
  return x * 5 + 81;
}

export function trimGroup7(x: number): number {
  if (x < 0) return formatRow_m002(-x);
  return x * 4 + 64;
}
