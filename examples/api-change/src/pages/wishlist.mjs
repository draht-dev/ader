import { formatPrice } from "../price.mjs";

export function wishlistLine(amount, showCents = true) {
  return "wishlist: " + formatPrice(amount, "USD", showCents);
}
