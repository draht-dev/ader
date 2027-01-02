import { formatPrice } from "../price.mjs";

export function bundleLine(amount) {
  return "bundle: " + formatPrice(amount, "USD", false);
}
