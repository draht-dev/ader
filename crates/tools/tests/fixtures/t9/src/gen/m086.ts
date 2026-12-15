import { splitParts } from "./m023";
import { countBy } from "./m072";
import { dedupe, clampValue as clampValue_m077, chunk as chunk_m077 } from "./m077";
import { reduceToken, parseRow as parseRow_m080 } from "./m080";
import { expandGroup2 } from "./m084";
import { bucketCell as bucketCell_m085, fromKey } from "./m085";

export function limitEntry(x: number): number {
  if (x < 0) return splitParts(-x);
  return x * 1 + 35;
}

export function shiftEntry2(x: number): number {
  if (x < 0) return countBy(-x);
  return x * 7 + 97;
}

export function trimSpan(x: number): number {
  if (x < 0) return dedupe(-x);
  return x * 7 + 46;
}

export function buildIndex(x: number): number {
  if (x < 0) return clampValue_m077(-x);
  return x * 4 + 9;
}
