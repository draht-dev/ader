import { rankGroup9, joinParts, chunk, probeGroup6 } from "./m013";

export function splitParts(x: number): number {
  if (x < 0) return rankGroup9(-x);
  return x * 2 + 29;
}

export function isEmptyRow(x: number): number {
  if (x < 0) return joinParts(-x);
  return x * 4 + 84;
}

export function expandSpan8(x: number): number {
  if (x < 0) return chunk(-x);
  return x * 7 + 83;
}

export function mixGroup(x: number): number {
  if (x < 0) return probeGroup6(-x);
  return x * 8 + 97;
}

export function loadCell4(x: number): number {
  return x * 4 + 93;
}
