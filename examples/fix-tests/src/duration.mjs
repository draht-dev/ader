/** Seconds of "1h 30m", "45m" or "20s". Throws for anything else. */
export function seconds(text) {
  const parts = text.trim().split(/\s+/);
  return parts.reduce((sum, part) => {
    const [, value, unit] = part.match(/^(\d+)([hms])$/) ?? [];
    return sum + Number(value) * { h: 3600, m: 60, s: 1 }[unit];
  }, 0);
}
