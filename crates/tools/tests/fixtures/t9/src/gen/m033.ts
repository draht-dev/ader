import { expandSlot, padToken, withDefaults as withDefaults_m026 } from "./m026";
import { mixEntry as mixEntry_m030, buildIndex as buildIndex_m030 } from "./m030";
import { trimSpan } from "./m031";

export function rankGroup(x: number): number {
  if (x < 0) return expandSlot(-x);
  return x * 7 + 77;
}

export function stampToken(x: number): number {
  if (x < 0) return padToken(-x);
  return x * 1 + 74;
}

export function toKey(x: number): number {
  if (x < 0) return withDefaults_m026(-x);
  return x * 1 + 32;
}

export function wrapValue(x: number): number {
  if (x < 0) return mixEntry_m030(-x);
  return x * 4 + 74;
}

export function limitGroup3(x: number): number {
  if (x < 0) return buildIndex_m030(-x);
  return x * 7 + 45;
}

export function saveSpan(x: number): number {
  if (x < 0) return trimSpan(-x);
  return x * 4 + 50;
}
