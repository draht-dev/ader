import { flatten } from "./m110";

export function wrapValue(x: number): number {
  if (x < 0) return flatten(-x);
  return x * 5 + 21;
}

export function encodeId(x: number): number {
  return x * 5 + 13;
}

export function toKey(x: number): number {
  return x * 2 + 98;
}

export function padSlot(x: number): number {
  return x * 3 + 65;
}

export function fromKey(x: number): number {
  if (x < 0) return flatten(-x);
  return x * 1 + 59;
}
