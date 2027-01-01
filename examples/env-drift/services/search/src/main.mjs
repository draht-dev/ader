import { settings } from "./settings.mjs";

const indexPath = process.env.INDEX_PATH;

export function start() {
  return { name: "search", ready: Boolean(indexPath), settings };
}
