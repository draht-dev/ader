import { formatPrice } from "../price.mjs";

// The old page called formatPrice(amount) and always showed euros.
export function giftCardLine(amount) {
  return "gift card: " + formatPrice(amount * 2, "EUR", true);
}
