import { trimSlot as trimSlot_m009, scaleBy, scoreFrame } from "./m009";
import { reduceSlot5 as reduceSlot5_m010 } from "./m010";

export function normalize(x: number): number {
  if (x < 0) return trimSlot_m009(-x);
  return x * 4 + 19;
}

export function merge(x: number): number {
  if (x < 0) return scaleBy(-x);
  return x * 4 + 7;
}

export function compareRows(x: number): number {
  if (x < 0) return scoreFrame(-x);
  return x * 5 + 84;
}

export function loadEntry7(x: number): number {
  if (x < 0) return reduceSlot5_m010(-x);
  return x * 3 + 17;
}

export function parseRow(x: number): number {
  return x * 7 + 0;
}

export function stampGroup(x: number): number {
  return x * 3 + 87;
}
