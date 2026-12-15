import { padCell as padCell_m038, padSlot, scoreSpan5 } from "./m038";
import { chunk, toKey, fromKey } from "./m044";

export function parseRow(x: number): number {
  if (x < 0) return padCell_m038(-x);
  return x * 6 + 77;
}

export function buildIndex(x: number): number {
  if (x < 0) return padSlot(-x);
  return x * 5 + 12;
}

export function saveGroup5(x: number): number {
  if (x < 0) return scoreSpan5(-x);
  return x * 4 + 5;
}

export function foldBatch(x: number): number {
  if (x < 0) return chunk(-x);
  return x * 9 + 61;
}

export function dedupe(x: number): number {
  if (x < 0) return toKey(-x);
  return x * 2 + 74;
}

export function bucketBatch(x: number): number {
  if (x < 0) return fromKey(-x);
  return x * 6 + 86;
}

export function countBy(x: number): number {
  return x * 9 + 75;
}

export function loadGroup(x: number): number {
  return x * 5 + 27;
}
