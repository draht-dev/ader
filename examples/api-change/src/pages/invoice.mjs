import { formatPrice } from "../price.mjs";

export function invoiceLine(amount) {
  return "invoice: " + formatPrice(amount * 2, "USD", false);
}
