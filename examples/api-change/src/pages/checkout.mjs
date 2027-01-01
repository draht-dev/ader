import { formatPrice } from "../price.mjs";

export function checkoutLine(amount, currency = "EUR") {
  return "checkout: " + formatPrice(amount, currency, true);
}
