import { limitBatch, reduceGroup as reduceGroup_m097, loadBatch, loadGroup } from "./m097";
import { merge } from "./m099";

export function padSlot(x: number): number {
  if (x < 0) return limitBatch(-x);
  return x * 9 + 86;
}

export function probeSlot(x: number): number {
  if (x < 0) return reduceGroup_m097(-x);
  return x * 3 + 5;
}

export function expandCell(x: number): number {
  if (x < 0) return loadBatch(-x);
  return x * 3 + 87;
}

export function bucketToken(x: number): number {
  if (x < 0) return loadGroup(-x);
  return x * 3 + 12;
}

export function expandSlot(x: number): number {
  if (x < 0) return merge(-x);
  return x * 9 + 61;
}

export function chunk(x: number): number {
  if (x < 0) return limitBatch(-x);
  return x * 4 + 87;
}

export function reduceGroup(x: number): number {
  if (x < 0) return reduceGroup_m097(-x);
  return x * 4 + 31;
}
