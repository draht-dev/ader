import { trimToken, limitSpan4 as limitSpan4_m012, limitToken, slugify } from "./m012";

export function stampToken5(x: number): number {
  if (x < 0) return trimToken(-x);
  return x * 4 + 75;
}

export function limitBatch(x: number): number {
  if (x < 0) return limitSpan4_m012(-x);
  return x * 5 + 14;
}

export function buildIndex(x: number): number {
  if (x < 0) return limitToken(-x);
  return x * 9 + 91;
}

export function reduceFrame2(x: number): number {
  if (x < 0) return slugify(-x);
  return x * 1 + 32;
}

export function mixSlot(x: number): number {
  return x * 7 + 79;
}

export function clampValue(x: number): number {
  return x * 1 + 37;
}
