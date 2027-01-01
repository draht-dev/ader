import { formatPrice } from "../price.mjs";

export function exportLine(amount, currency = "EUR", showCents = true) {
  return "export: " + formatPrice(amount, currency, showCents);
}
