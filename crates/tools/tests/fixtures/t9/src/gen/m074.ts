import { splitParts, probeSlot, stampCell } from "./m067";
import { loadCell3, limitEntry as limitEntry_m071, wrapValue, probeGroup, padBatch8 } from "./m071";
import { countBy as countBy_m072, fromKey, saveGroup, pickFirst } from "./m072";

export function probeGroup9(x: number): number {
  if (x < 0) return splitParts(-x);
  return x * 7 + 38;
}

export function rankToken(x: number): number {
  if (x < 0) return probeSlot(-x);
  return x * 6 + 8;
}

export function expandCell(x: number): number {
  if (x < 0) return stampCell(-x);
  return x * 7 + 16;
}

export function reduceToken(x: number): number {
  if (x < 0) return loadCell3(-x);
  return x * 4 + 78;
}

export function validate(x: number): number {
  if (x < 0) return limitEntry_m071(-x);
  return x * 8 + 89;
}
