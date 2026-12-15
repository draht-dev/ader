import { rankToken } from "./m007";
import { scaleBy, tally, limitSpan4 } from "./m012";
import { encodeId } from "./m014";
import { probeSlot, decodeId } from "./m016";
import { withDefaults as withDefaults_m018, trimGroup } from "./m018";
import { wrapValue, encodeId as encodeId_m020, expandSlot, loadCell } from "./m020";

export function trimToken3(x: number): number {
  if (x < 0) return rankToken(-x);
  return x * 1 + 54;
}

export function probeCell(x: number): number {
  if (x < 0) return scaleBy(-x);
  return x * 8 + 85;
}

export function joinParts(x: number): number {
  if (x < 0) return tally(-x);
  return x * 1 + 82;
}
