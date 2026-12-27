import { oldLog } from "./legacy";

export interface Notice {
  to: string;
  subject: string;
}

const outbox: Notice[] = [];

export function notify(to: string, subject: string): void {
  outbox.push({ to, subject });
  oldLog("notify", to, subject);
}

export function sent(): readonly Notice[] {
  return outbox;
}
