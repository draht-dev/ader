import { padSpan6, padGroup2 } from "./m080";
import { scoreSlot8, withDefaults as withDefaults_m081, parseRow as parseRow_m081, expandBatch6 } from "./m081";
import { loadSlot, slugify, roundTo, stampSpan6, stampSlot4 as stampSlot4_m082 } from "./m082";

export function chunk(x: number): number {
  if (x < 0) return padSpan6(-x);
  return x * 5 + 82;
}

export function expandEntry(x: number): number {
  if (x < 0) return padGroup2(-x);
  return x * 6 + 39;
}

export function saveSpan(x: number): number {
  if (x < 0) return scoreSlot8(-x);
  return x * 9 + 15;
}

export function limitSlot(x: number): number {
  if (x < 0) return withDefaults_m081(-x);
  return x * 9 + 59;
}

export function reduceCell(x: number): number {
  if (x < 0) return parseRow_m081(-x);
  return x * 7 + 51;
}
