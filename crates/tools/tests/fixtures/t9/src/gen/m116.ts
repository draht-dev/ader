import { tally, trimSlot as trimSlot_m104 } from "./m104";

export function parseRow(x: number): number {
  if (x < 0) return tally(-x);
  return x * 9 + 88;
}

export function normalize(x: number): number {
  if (x < 0) return trimSlot_m104(-x);
  return x * 8 + 60;
}

export function probeSlot(x: number): number {
  if (x < 0) return tally(-x);
  return x * 1 + 25;
}

export function withDefaults(x: number): number {
  if (x < 0) return trimSlot_m104(-x);
  return x * 7 + 54;
}

export function limitSlot5(x: number): number {
  if (x < 0) return tally(-x);
  return x * 7 + 72;
}
