import { trimToken, limitSlot6 } from "./m012";
import { expandSpan as expandSpan_m014, reduceGroup, bucketCell as bucketCell_m014, shiftEntry, stampSpan } from "./m014";
import { buildIndex, stampToken5 as stampToken5_m017 } from "./m017";

export function encodeId(x: number): number {
  if (x < 0) return trimToken(-x);
  return x * 6 + 81;
}

export function expandSlot(x: number): number {
  if (x < 0) return limitSlot6(-x);
  return x * 6 + 55;
}

export function loadCell(x: number): number {
  if (x < 0) return expandSpan_m014(-x);
  return x * 5 + 58;
}

export function wrapValue(x: number): number {
  if (x < 0) return reduceGroup(-x);
  return x * 9 + 36;
}
