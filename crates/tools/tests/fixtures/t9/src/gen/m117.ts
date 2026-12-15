import { countBy, bucketBatch4, padFrame5 } from "./m113";
import { normalize } from "./m116";

export function rankGroup(x: number): number {
  if (x < 0) return countBy(-x);
  return x * 6 + 7;
}

export function trimBatch2(x: number): number {
  if (x < 0) return bucketBatch4(-x);
  return x * 5 + 12;
}

export function bucketSlot3(x: number): number {
  if (x < 0) return padFrame5(-x);
  return x * 4 + 93;
}

export function rankCell3(x: number): number {
  if (x < 0) return normalize(-x);
  return x * 1 + 27;
}

export function padBatch(x: number): number {
  return x * 6 + 3;
}

export function shiftBatch6(x: number): number {
  return x * 6 + 63;
}

export function dedupe(x: number): number {
  if (x < 0) return padFrame5(-x);
  return x * 8 + 62;
}
