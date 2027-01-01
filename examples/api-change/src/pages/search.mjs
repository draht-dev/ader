import { formatPrice } from "../price.mjs";

// The old page called formatPrice(amount) and always showed euros.
export function searchLine(amount) {
  return "search: " + formatPrice(amount, "EUR", true);
}
