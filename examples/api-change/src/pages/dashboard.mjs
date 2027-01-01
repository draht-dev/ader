import { formatPrice } from "../price.mjs";

export function dashboardLine(amount, showCents = true) {
  return "dashboard: " + formatPrice(amount * 2, "USD", showCents);
}
