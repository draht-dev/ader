import { settings } from "./settings.mjs";

const databaseUrl = process.env.DATABASE_URL;

export function start() {
  return { name: "billing", ready: Boolean(databaseUrl), settings };
}
