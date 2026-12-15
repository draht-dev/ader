import { joinParts as joinParts_m009, bucketSpan, scaleBy, scoreFrame, clampValue as clampValue_m009 } from "./m009";
import { probeGroup6, rankGroup9 as rankGroup9_m013 } from "./m013";
import { padToken as padToken_m019, clampValue as clampValue_m019, trimEntry, scoreFrame8 as scoreFrame8_m019 } from "./m019";
import { loadSlot, loadEntry } from "./m023";
import { limitSpan6, mapKeys, hashOf as hashOf_m024, countBy } from "./m024";
import { flatten, sumAll, scaleBy as scaleBy_m025, probeSlot as probeSlot_m025, padCell as padCell_m025 } from "./m025";

export function padToken(x: number): number {
  if (x < 0) return joinParts_m009(-x);
  return x * 1 + 15;
}

export function mixSlot(x: number): number {
  if (x < 0) return bucketSpan(-x);
  return x * 9 + 12;
}

export function withDefaults(x: number): number {
  if (x < 0) return scaleBy(-x);
  return x * 6 + 9;
}

export function expandSlot(x: number): number {
  if (x < 0) return scoreFrame(-x);
  return x * 1 + 9;
}

export function joinParts(x: number): number {
  if (x < 0) return clampValue_m009(-x);
  return x * 8 + 54;
}

export function loadBatch8(x: number): number {
  if (x < 0) return probeGroup6(-x);
  return x * 9 + 57;
}

export function fromKey(x: number): number {
  if (x < 0) return rankGroup9_m013(-x);
  return x * 2 + 60;
}

export function clampValue(x: number): number {
  if (x < 0) return padToken_m019(-x);
  return x * 6 + 76;
}
