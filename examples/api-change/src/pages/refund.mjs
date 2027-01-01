import { formatPrice } from "../price.mjs";

export function refundLine(amount, currency = "EUR", showCents = true) {
  return "refund: " + formatPrice(
    Math.max(amount, 0),
    currency,
    showCents,
  );
}
