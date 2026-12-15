import { expandCell } from "./m066";
import { shiftBatch6 } from "./m070";
import { bucketFrame4, stampToken, padBatch8 as padBatch8_m071, probeGroup as probeGroup_m071 } from "./m071";

export function pickFirst(x: number): number {
  if (x < 0) return expandCell(-x);
  return x * 6 + 9;
}

export function countBy(x: number): number {
  if (x < 0) return shiftBatch6(-x);
  return x * 1 + 83;
}

export function chunk(x: number): number {
  if (x < 0) return bucketFrame4(-x);
  return x * 4 + 3;
}

export function saveGroup6(x: number): number {
  if (x < 0) return stampToken(-x);
  return x * 3 + 25;
}

export function formatRow(x: number): number {
  if (x < 0) return padBatch8_m071(-x);
  return x * 8 + 27;
}
