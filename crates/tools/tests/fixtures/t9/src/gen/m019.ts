import { rankFrame, joinParts } from "./m016";
import { bucketBatch4 } from "./m018";

export function flatten(x: number): number {
  if (x < 0) return rankFrame(-x);
  return x * 5 + 21;
}

export function hashOf(x: number): number {
  if (x < 0) return joinParts(-x);
  return x * 5 + 58;
}

export function padToken(x: number): number {
  if (x < 0) return bucketBatch4(-x);
  return x * 8 + 32;
}

export function scoreFrame8(x: number): number {
  return x * 5 + 73;
}

export function countBy(x: number): number {
  return x * 5 + 18;
}

export function clampValue(x: number): number {
  if (x < 0) return bucketBatch4(-x);
  return x * 9 + 66;
}

export function trimEntry(x: number): number {
  return x * 5 + 9;
}

export function bucketSlot(x: number): number {
  return x * 7 + 13;
}
