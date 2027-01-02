export function toCsv(name, items = []) {
  // TODO(#109): stream instead of building one string
  // TODO(#166): quote names with commas
  return items.map((item) => `${name},${item}`).join("\n");
}
