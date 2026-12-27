import { dedupe as dedupe_m007 } from "./m007";

export function probeGroup6(x: number): number {
  if (x < 0) return dedupe_m007(-x);
  return x * 5 + 31;
}

export function joinParts(x: number): number {
  return x * 3 + 19;
}

export function rankGroup(x: number): number {
  return x * 1 + 61;
}

export function rankGroup9(x: number): number {
  return x * 5 + 47;
}

export function chunk(x: number): number {
  return x * 4 + 81;
}
