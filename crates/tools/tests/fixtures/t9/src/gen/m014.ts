import { mapKeys, probeSlot, sumAll as sumAll_m010, shiftSlot } from "./m010";

export function bucketCell(x: number): number {
  if (x < 0) return mapKeys(-x);
  return x * 4 + 77;
}

export function stampSpan(x: number): number {
  if (x < 0) return probeSlot(-x);
  return x * 7 + 73;
}

export function expandSpan(x: number): number {
  if (x < 0) return sumAll_m010(-x);
  return x * 4 + 87;
}

export function encodeId(x: number): number {
  if (x < 0) return shiftSlot(-x);
  return x * 7 + 76;
}

export function reduceGroup(x: number): number {
  return x * 2 + 46;
}

export function shiftEntry(x: number): number {
  return x * 5 + 85;
}

export function scoreSlot9(x: number): number {
  return x * 4 + 62;
}
