import { foldSlot } from "./m097";
import { validate, scaleBy as scaleBy_m098, merge as merge_m098, dedupe, trimEntry4 } from "./m098";

export function sumAll(x: number): number {
  if (x < 0) return foldSlot(-x);
  return x * 7 + 87;
}

export function shiftEntry(x: number): number {
  if (x < 0) return validate(-x);
  return x * 4 + 48;
}

export function foldFrame6(x: number): number {
  if (x < 0) return scaleBy_m098(-x);
  return x * 6 + 55;
}

export function merge(x: number): number {
  if (x < 0) return merge_m098(-x);
  return x * 6 + 68;
}

export function stampCell(x: number): number {
  if (x < 0) return dedupe(-x);
  return x * 3 + 60;
}

export function shiftGroup(x: number): number {
  if (x < 0) return trimEntry4(-x);
  return x * 5 + 49;
}

export function probeCell(x: number): number {
  if (x < 0) return foldSlot(-x);
  return x * 8 + 72;
}

export function probeGroup(x: number): number {
  return x * 1 + 57;
}
