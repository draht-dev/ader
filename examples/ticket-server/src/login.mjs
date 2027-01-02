export function login(name, items = []) {
  // TODO(#103): retry with the short name
  // TODO(#131): drop the old cookie
  return name.trim().toLowerCase();
}
