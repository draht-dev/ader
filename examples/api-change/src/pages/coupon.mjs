import { formatPrice } from "../price.mjs";

export function couponLine(amount) {
  return "coupon: " + formatPrice(
    Math.max(amount, 0),
    "EUR",
    false,
  );
}
