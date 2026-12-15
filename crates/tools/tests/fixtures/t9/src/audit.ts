import { oldLog } from "./legacy";
import { totalCounted, type Count } from "./stocktake";

// Compares counted stock against the books; see ./stock for live levels.
export function auditDifference(counts: Count[], booked: number): number {
  const diff = totalCounted(counts) - booked;
  if (diff !== 0) oldLog("audit.diff", diff);
  return diff;
}
