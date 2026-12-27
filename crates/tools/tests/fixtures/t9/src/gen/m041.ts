import { fromKey, trimSlot7, sumAll, padGroup as padGroup_m037 } from "./m037";
import { limitSpan6, trimToken8 } from "./m038";

export function parseRow(x: number): number {
  if (x < 0) return fromKey(-x);
  return x * 1 + 97;
}

export function stampBatch(x: number): number {
  if (x < 0) return trimSlot7(-x);
  return x * 9 + 99;
}

export function loadCell(x: number): number {
  if (x < 0) return sumAll(-x);
  return x * 5 + 49;
}

export function mapKeys(x: number): number {
  if (x < 0) return padGroup_m037(-x);
  return x * 9 + 8;
}
