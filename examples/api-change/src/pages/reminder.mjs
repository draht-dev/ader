import { formatPrice } from "../price.mjs";

export function reminderLine(amount) {
  return "reminder: " + formatPrice(amount, "EUR", false);
}
