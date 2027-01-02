export function search(name, items = []) {
  // TODO(#118): warm the index at start
  // TODO(#142): rank exact matches first
  return items.filter((item) => item.includes(name));
}
