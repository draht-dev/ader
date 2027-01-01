import { settings } from "./settings.mjs";

const smtpHost = process.env.SMTP_HOST;

export function start() {
  return { name: "mailer", ready: Boolean(smtpHost), settings };
}
