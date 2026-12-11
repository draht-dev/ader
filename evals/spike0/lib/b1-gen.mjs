// Deterministic transfer log for B1, larger than the budget.max_file_kb the task sets (64).
// Usage: node b1-gen.mjs > data/transfers.log   (7000 lines, about 340 KiB)
// Line: <id> <iso-timestamp> <status> <bytes> <node>. The id of line N is tx-<N, 6 digits>, so the "late" line
// the prompt asks about (tx-006500) sits far behind the first 64 KiB.
let s = 4242;
const rnd = () => ((s = (s * 1103515245 + 12345) % 2147483648), s / 2147483648);
const int = (lo, hi) => lo + Math.floor(rnd() * (hi - lo + 1));
const pad = (n, w) => String(n).padStart(w, "0");
const statuses = [200, 200, 200, 200, 200, 200, 201, 304, 404, 500];
const out = [];
for (let n = 1; n <= 7000; n++) {
  const t = new Date(Date.UTC(2026, 2, 1, 0, 0, n * 11));
  out.push(`tx-${pad(n, 6)} ${t.toISOString().slice(0, 19)}Z ${statuses[int(0, statuses.length - 1)]} ${int(120, 98000)} node-${pad(int(1, 24), 2)}`);
}
process.stdout.write(out.join("\n") + "\n");
