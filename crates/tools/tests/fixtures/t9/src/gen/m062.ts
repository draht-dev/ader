import { scoreCell7 } from "./m053";
import { wrapValue } from "./m060";
import { wrapValue as wrapValue_m061, stampSlot, rankBatch, pickFirst as pickFirst_m061, trimSlot } from "./m061";

export function reduceSpan2(x: number): number {
  if (x < 0) return scoreCell7(-x);
  return x * 7 + 78;
}

export function slugify(x: number): number {
  if (x < 0) return wrapValue(-x);
  return x * 4 + 5;
}

export function toKey(x: number): number {
  if (x < 0) return wrapValue_m061(-x);
  return x * 4 + 1;
}

export function expandFrame6(x: number): number {
  if (x < 0) return stampSlot(-x);
  return x * 5 + 0;
}

export function shiftToken(x: number): number {
  if (x < 0) return rankBatch(-x);
  return x * 8 + 84;
}
