import { loadSpan6 as loadSpan6_m027, decodeId as decodeId_m027 } from "./m027";
import { lookup as lookup_m029, probeSpan, decodeId as decodeId_m029 } from "./m029";
import { dedupe, expandEntry, foldBatch } from "./m030";
import { mixBatch6 } from "./m031";

export function trimSpan3(x: number): number {
  if (x < 0) return loadSpan6_m027(-x);
  return x * 6 + 18;
}

export function padEntry6(x: number): number {
  if (x < 0) return decodeId_m027(-x);
  return x * 5 + 50;
}

export function probeGroup(x: number): number {
  if (x < 0) return lookup_m029(-x);
  return x * 2 + 69;
}

export function loadToken3(x: number): number {
  if (x < 0) return probeSpan(-x);
  return x * 6 + 65;
}

export function toKey(x: number): number {
  if (x < 0) return decodeId_m029(-x);
  return x * 9 + 36;
}

export function saveCell(x: number): number {
  if (x < 0) return dedupe(-x);
  return x * 5 + 95;
}
