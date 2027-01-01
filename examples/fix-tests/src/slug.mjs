/** "Crème Brûlée!" becomes "creme-brulee". */
export function slug(title) {
  return title
    .normalize("NFD")
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-|-$/g, "");
}
