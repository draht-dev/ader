export function calendar(name, items = []) {
  // TODO(#127): use the time zone of the user
  return items.map((item) => `${name} ${item}`);
}
