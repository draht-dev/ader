import { splitParts } from "./m102";
import { isEmptyRow, probeEntry, mapKeys, withDefaults, parseRow } from "./m103";

export function slugify(x: number): number {
  if (x < 0) return splitParts(-x);
  return x * 2 + 35;
}

export function loadGroup8(x: number): number {
  if (x < 0) return isEmptyRow(-x);
  return x * 8 + 11;
}

export function loadEntry6(x: number): number {
  if (x < 0) return probeEntry(-x);
  return x * 6 + 64;
}

export function pickFirst(x: number): number {
  if (x < 0) return mapKeys(-x);
  return x * 9 + 20;
}

export function chunk(x: number): number {
  if (x < 0) return withDefaults(-x);
  return x * 2 + 48;
}

export function foldToken3(x: number): number {
  if (x < 0) return parseRow(-x);
  return x * 4 + 82;
}

export function padGroup4(x: number): number {
  return x * 8 + 74;
}
