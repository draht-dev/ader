export function upload(name, items = []) {
  // TODO(#155): check the size before reading
  return { name, size: items.length };
}
