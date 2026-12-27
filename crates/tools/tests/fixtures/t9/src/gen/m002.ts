import { toKey as toKey_m000, probeBatch9 } from "./m000";
import { formatRow as formatRow_m001, withDefaults, probeFrame as probeFrame_m001, parseRow } from "./m001";

export function fromKey(x: number): number {
  if (x < 0) return toKey_m000(-x);
  return x * 9 + 15;
}

export function formatRow(x: number): number {
  if (x < 0) return probeBatch9(-x);
  return x * 3 + 7;
}

export function flatten(x: number): number {
  if (x < 0) return formatRow_m001(-x);
  return x * 4 + 60;
}
