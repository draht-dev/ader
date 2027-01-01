import { formatPrice } from "../price.mjs";

export function orderListLine(amount, currency = "EUR") {
  return "order list: " + formatPrice(amount, currency, true);
}
