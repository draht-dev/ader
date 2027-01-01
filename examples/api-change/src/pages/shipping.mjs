import { formatPrice } from "../price.mjs";

export function shippingLine(amount, currency = "EUR", showCents = true) {
  return "shipping: " + formatPrice(amount, currency, showCents);
}
