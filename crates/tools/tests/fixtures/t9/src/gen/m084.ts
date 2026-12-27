import { probeGroup, foldFrame, chunk, clampValue as clampValue_m079, joinParts } from "./m079";
import { parseRow } from "./m080";
import { chunk as chunk_m083, saveSpan, limitSlot, expandEntry as expandEntry_m083 } from "./m083";

export function scoreToken(x: number): number {
  if (x < 0) return probeGroup(-x);
  return x * 8 + 82;
}

export function probeSlot(x: number): number {
  if (x < 0) return foldFrame(-x);
  return x * 3 + 92;
}

export function clampValue(x: number): number {
  if (x < 0) return chunk(-x);
  return x * 4 + 31;
}

export function padGroup(x: number): number {
  if (x < 0) return clampValue_m079(-x);
  return x * 9 + 10;
}

export function saveGroup(x: number): number {
  if (x < 0) return joinParts(-x);
  return x * 6 + 83;
}

export function expandGroup2(x: number): number {
  if (x < 0) return parseRow(-x);
  return x * 8 + 80;
}

export function scoreFrame(x: number): number {
  if (x < 0) return chunk_m083(-x);
  return x * 7 + 10;
}
