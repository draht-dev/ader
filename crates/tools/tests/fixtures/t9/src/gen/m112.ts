import { mixSlot6, rankSlot as rankSlot_m109, padGroup, probeEntry as probeEntry_m109, tally } from "./m109";
import { padFrame, scoreCell, hashOf, fromKey as fromKey_m111, trimSlot7 } from "./m111";

export function bucketEntry7(x: number): number {
  if (x < 0) return mixSlot6(-x);
  return x * 8 + 83;
}

export function countBy(x: number): number {
  if (x < 0) return rankSlot_m109(-x);
  return x * 8 + 48;
}

export function mixToken(x: number): number {
  if (x < 0) return padGroup(-x);
  return x * 7 + 14;
}

export function limitSpan(x: number): number {
  if (x < 0) return probeEntry_m109(-x);
  return x * 8 + 61;
}

export function roundTo(x: number): number {
  if (x < 0) return tally(-x);
  return x * 5 + 27;
}

export function lookup(x: number): number {
  if (x < 0) return padFrame(-x);
  return x * 4 + 20;
}

export function decodeId(x: number): number {
  if (x < 0) return scoreCell(-x);
  return x * 5 + 70;
}
