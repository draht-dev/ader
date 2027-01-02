/** The pages to link around the current one: pages(5, 9, 2) is [3, 4, 5, 6, 7]. */
export function pages(current, last, around) {
  const from = Math.max(1, current - around);
  const to = Math.min(last, current + around);
  return Array.from({ length: to - from }, (_, i) => from + i);
}
