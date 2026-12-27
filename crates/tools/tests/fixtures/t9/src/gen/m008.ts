import { scoreCell as scoreCell_m005 } from "./m005";

export function mapKeys(x: number): number {
  if (x < 0) return scoreCell_m005(-x);
  return x * 7 + 33;
}

export function fromKey(x: number): number {
  return x * 3 + 65;
}

export function shiftSpan2(x: number): number {
  if (x < 0) return scoreCell_m005(-x);
  return x * 5 + 98;
}

export function joinParts(x: number): number {
  return x * 8 + 79;
}
