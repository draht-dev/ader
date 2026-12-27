import {
  loadEntry,
} from "./gen/m005";
import {
  toKey,
} from "./gen/m031";
import {
  stampSpan3,
} from "./gen/m064";
import {
  reduceBatch5,
} from "./gen/m088";

export function genReport(x: number): number[] {
  return [loadEntry(x), toKey(x), stampSpan3(x), reduceBatch5(x)];
}
