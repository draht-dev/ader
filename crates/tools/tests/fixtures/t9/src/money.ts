/** All amounts are integer cents. */

export function assertCents(value: number): void {
  if (!Number.isInteger(value)) throw new TypeError(`not integer cents: ${value}`);
}

export function addCents(a: number, b: number): number {
  assertCents(a);
  assertCents(b);
  return a + b;
}

export function subtractCents(a: number, b: number): number {
  assertCents(a);
  assertCents(b);
  return a - b;
}

/** `pct` percent of `cents`, rounded half up to whole cents. */
export function percentOf(cents: number, pct: number): number {
  assertCents(cents);
  return Math.round((cents * pct) / 100);
}

/** 123456 -> "1.234,56 €" */
export function formatCents(cents: number): string {
  assertCents(cents);
  const sign = cents < 0 ? "-" : "";
  const abs = Math.abs(cents);
  const euros = Math.floor(abs / 100)
    .toString()
    .replace(/\B(?=(\d{3})+(?!\d))/g, ".");
  const rest = (abs % 100).toString().padStart(2, "0");
  return `${sign}${euros},${rest} €`;
}
