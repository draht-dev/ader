import { addCents } from "./money";

/** Refund amount for returned lines, as negative cents. */
export function refundCents(unitCents: number, quantity: number): number {
  const refund = -(unitCents * quantity);
  return refund;
}

export function balanceAfterRefund(balanceCents: number, refund: number): number {
  return addCents(balanceCents, refund);
}
