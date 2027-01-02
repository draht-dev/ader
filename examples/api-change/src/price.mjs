const SIGNS = { EUR: "€", USD: "$", PLN: "zł" };

/** formatPrice(1250, "EUR", true) is "12.50 €". Without cents the amount is rounded: "13 €". */
export function formatPrice(amount, currency, cents) {
  const value = cents ? (amount / 100).toFixed(2) : String(Math.round(amount / 100));
  return `${value} ${SIGNS[currency] ?? currency}`;
}
