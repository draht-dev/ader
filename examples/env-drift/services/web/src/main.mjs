import { settings } from "./settings.mjs";

const apiUrl = process.env.API_URL;

export function start() {
  return { name: "web", ready: Boolean(apiUrl), settings };
}
