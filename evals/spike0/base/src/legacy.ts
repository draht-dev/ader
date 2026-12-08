import { logger } from "./logger";

/** @deprecated Use `logger.info` from `./logger`. */
export function oldLog(msg: string, ...args: unknown[]): void {
  logger.info(msg, ...args);
}
