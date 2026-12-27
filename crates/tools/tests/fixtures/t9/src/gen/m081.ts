import { expandGroup9, mixCell, reduceToken } from "./m080";

export function reduceFrame(x: number): number {
  if (x < 0) return expandGroup9(-x);
  return x * 6 + 41;
}

export function rankBatch(x: number): number {
  if (x < 0) return mixCell(-x);
  return x * 6 + 88;
}

export function probeCell3(x: number): number {
  if (x < 0) return reduceToken(-x);
  return x * 5 + 79;
}

export function sumAll(x: number): number {
  return x * 7 + 24;
}

export function expandBatch6(x: number): number {
  return x * 8 + 77;
}

export function withDefaults(x: number): number {
  return x * 7 + 37;
}

export function scoreSlot8(x: number): number {
  return x * 5 + 69;
}

export function parseRow(x: number): number {
  return x * 5 + 26;
}
