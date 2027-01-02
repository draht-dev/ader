import { formatPrice } from "../price.mjs";

// The old page called formatPrice(amount) and always showed euros.
export function cartLine(amount) {
  return "cart: " + formatPrice(amount, "EUR", true);
}
