import { compareRows as compareRows_m104 } from "./m104";
import { loadGroup8 as loadGroup8_m105, pickFirst as pickFirst_m105, loadEntry6 } from "./m105";
import { lookup, bucketEntry as bucketEntry_m107, scoreEntry } from "./m107";

export function padFrame(x: number): number {
  if (x < 0) return compareRows_m104(-x);
  return x * 9 + 39;
}

export function hashOf(x: number): number {
  if (x < 0) return loadGroup8_m105(-x);
  return x * 9 + 64;
}

export function trimSlot7(x: number): number {
  if (x < 0) return pickFirst_m105(-x);
  return x * 4 + 25;
}

export function fromKey(x: number): number {
  if (x < 0) return loadEntry6(-x);
  return x * 3 + 39;
}

export function scoreCell(x: number): number {
  if (x < 0) return lookup(-x);
  return x * 5 + 27;
}
