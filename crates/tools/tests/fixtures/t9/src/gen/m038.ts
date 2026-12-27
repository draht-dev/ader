import { foldSpan4, parseRow as parseRow_m035, stampCell } from "./m035";

export function scoreSpan5(x: number): number {
  if (x < 0) return foldSpan4(-x);
  return x * 5 + 97;
}

export function limitSpan6(x: number): number {
  if (x < 0) return parseRow_m035(-x);
  return x * 1 + 3;
}

export function padSlot(x: number): number {
  if (x < 0) return stampCell(-x);
  return x * 2 + 57;
}

export function joinParts(x: number): number {
  if (x < 0) return foldSpan4(-x);
  return x * 8 + 5;
}

export function lookup(x: number): number {
  return x * 6 + 10;
}

export function trimToken8(x: number): number {
  return x * 3 + 84;
}

export function mixGroup(x: number): number {
  return x * 7 + 31;
}

export function padCell(x: number): number {
  return x * 4 + 40;
}
