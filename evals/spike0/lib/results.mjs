import { readFileSync } from "node:fs";

export function readTsv(file) {
  const [header, ...lines] = readFileSync(file, "utf8").replace(/\n+$/, "").split("\n");
  const columns = header.split("\t");
  return lines.map(line => {
    const values = line.split("\t");
    return Object.fromEntries(columns.map((c, i) => [c, values[i]]));
  });
}

// The Spike 0 convention excludes cache writes. Unknown counts stay unknown.
export function spikeTokens(row) {
  const counts = [row.input, row.cache_read, row.output];
  return counts.every(x => /^\d+$/.test(x)) ? counts.reduce((sum, x) => sum + Number(x), 0) : null;
}
