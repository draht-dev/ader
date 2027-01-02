import { formatPrice } from "../price.mjs";

export function productLine(amount, currency = "EUR") {
  return "product: " + formatPrice(amount * 2, currency, true);
}
