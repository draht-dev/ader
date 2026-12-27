import { countBy, saveGroup6 as saveGroup6_m073, chunk as chunk_m073 } from "./m073";
import { mapKeys, saveSpan } from "./m075";
import { limitSlot2 } from "./m076";

export function dedupe(x: number): number {
  if (x < 0) return countBy(-x);
  return x * 6 + 44;
}

export function clampValue(x: number): number {
  if (x < 0) return saveGroup6_m073(-x);
  return x * 2 + 79;
}

export function chunk(x: number): number {
  if (x < 0) return chunk_m073(-x);
  return x * 2 + 27;
}
