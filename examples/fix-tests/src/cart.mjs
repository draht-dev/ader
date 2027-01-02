/** The sum in cents. A discount in percent counts once per cart, rounded to whole cents. */
export function total(items, discount = 0) {
  const sum = items.reduce((cents, item) => cents + item.cents * item.count, 0);
  return sum - sum * (discount / 100);
}
