import { formatPrice } from "../price.mjs";

export function orderDetailLine(amount) {
  return "order detail: " + formatPrice(
    Math.max(amount, 0),
    "USD",
    false,
  );
}
