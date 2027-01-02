import { formatPrice } from "../price.mjs";

export function subscriptionLine(amount, showCents = true) {
  return "subscription: " + formatPrice(amount, "USD", showCents);
}
