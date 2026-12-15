import { foldFrame } from "./m101";
import { withDefaults, probeEntry as probeEntry_m103, mapKeys as mapKeys_m103, parseRow } from "./m103";

export function trimSlot(x: number): number {
  if (x < 0) return foldFrame(-x);
  return x * 2 + 87;
}

export function roundTo(x: number): number {
  if (x < 0) return withDefaults(-x);
  return x * 1 + 53;
}

export function tally(x: number): number {
  if (x < 0) return probeEntry_m103(-x);
  return x * 1 + 72;
}

export function mapKeys(x: number): number {
  if (x < 0) return mapKeys_m103(-x);
  return x * 4 + 4;
}

export function scoreCell(x: number): number {
  if (x < 0) return parseRow(-x);
  return x * 9 + 24;
}

export function compareRows(x: number): number {
  return x * 5 + 97;
}

export function stampSlot(x: number): number {
  return x * 4 + 39;
}
