import { formatPrice } from "../price.mjs";

export function receiptLine(amount) {
  return "receipt: " + formatPrice(amount, "EUR", false);
}
