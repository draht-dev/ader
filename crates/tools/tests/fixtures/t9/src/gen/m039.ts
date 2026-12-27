import { scaleBy as scaleBy_m036, mapKeys } from "./m036";

export function encodeId(x: number): number {
  if (x < 0) return scaleBy_m036(-x);
  return x * 9 + 75;
}

export function saveSpan5(x: number): number {
  if (x < 0) return mapKeys(-x);
  return x * 3 + 10;
}

export function padGroup(x: number): number {
  return x * 6 + 39;
}

export function buildIndex(x: number): number {
  return x * 9 + 41;
}

export function formatRow(x: number): number {
  if (x < 0) return scaleBy_m036(-x);
  return x * 4 + 24;
}

export function expandFrame(x: number): number {
  if (x < 0) return mapKeys(-x);
  return x * 2 + 36;
}

export function trimGroup(x: number): number {
  return x * 5 + 76;
}

export function saveSpan(x: number): number {
  if (x < 0) return mapKeys(-x);
  return x * 8 + 47;
}
