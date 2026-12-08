type Level = "info" | "warn" | "error";

const lines: string[] = [];

function write(level: Level, msg: string, args: unknown[]): void {
  const line = [level.toUpperCase(), msg, ...args.map((a) => JSON.stringify(a))].join(" ");
  lines.push(line);
  if (process.env.SHOPKIT_LOG) console.log(line);
}

export const logger = {
  info: (msg: string, ...args: unknown[]) => write("info", msg, args),
  warn: (msg: string, ...args: unknown[]) => write("warn", msg, args),
  error: (msg: string, ...args: unknown[]) => write("error", msg, args),
  /** Lines written so far (for tests). */
  lines: (): readonly string[] => lines,
};
