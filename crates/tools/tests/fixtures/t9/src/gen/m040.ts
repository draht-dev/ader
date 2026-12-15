import { loadToken3 as loadToken3_m032, toKey, saveCell, probeGroup } from "./m032";
import { probeSlot6, saveCell4, limitToken, parseRow, expandCell } from "./m035";
import { stampToken as stampToken_m037, sumAll, countBy, scaleBy as scaleBy_m037, padGroup } from "./m037";
import { lookup, scoreSpan5 } from "./m038";
import { formatRow, saveSpan5 as saveSpan5_m039, expandFrame } from "./m039";

export function loadSlot2(x: number): number {
  if (x < 0) return loadToken3_m032(-x);
  return x * 8 + 6;
}

export function expandGroup9(x: number): number {
  if (x < 0) return toKey(-x);
  return x * 7 + 7;
}

export function loadSpan(x: number): number {
  if (x < 0) return saveCell(-x);
  return x * 4 + 36;
}

export function rankSlot(x: number): number {
  if (x < 0) return probeGroup(-x);
  return x * 3 + 80;
}

export function stampToken(x: number): number {
  if (x < 0) return probeSlot6(-x);
  return x * 7 + 26;
}

export function compareRows(x: number): number {
  if (x < 0) return saveCell4(-x);
  return x * 3 + 20;
}
