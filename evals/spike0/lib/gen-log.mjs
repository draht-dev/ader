// Deterministic access log for T7. Usage: node gen-log.mjs > data/access.log
let s = 198;
const rnd = () => ((s = (s * 1103515245 + 12345) % 2147483648), s / 2147483648);
const pick = (xs) => xs[Math.floor(rnd() * xs.length)];
// [path, weight, base ms, spread ms, slow-tail probability, tail ms]
const paths = [
  ["/api/products", 22, 20, 30, 0.02, 200],
  ["/api/cart", 18, 35, 40, 0.04, 400],
  ["/api/checkout", 10, 120, 90, 0.08, 1400],
  ["/api/search", 14, 60, 80, 0.07, 1200],
  ["/api/login", 6, 80, 40, 0.05, 900],
  ["/api/report", 8, 90, 60, 0.03, 700],
  ["/healthz", 20, 1, 3, 0, 0],
  ["/admin/export", 0.6, 1500, 900, 0.5, 4000],
];
const total = paths.reduce((a, p) => a + p[1], 0);
const out = [];
let t = Date.UTC(2026, 11, 1, 8, 0, 0);
for (let i = 0; i < 3000; i++) {
  let r = rnd() * total, p = paths[0];
  for (const q of paths) { if ((r -= q[1]) < 0) { p = q; break; } }
  const [path, , base, spread, tailP, tail] = p;
  let ms = Math.round(base + rnd() * spread + (rnd() < tailP ? rnd() * tail : 0));
  let status = rnd() < 0.06 ? pick([404, 500, 502]) : 200;
  if (path === "/api/report" && status === 200 && rnd() < 0.12) { status = 500; ms += 5000; }
  const method = path === "/api/checkout" || path === "/api/login" ? "POST" : "GET";
  t += Math.floor(rnd() * 1500);
  const ip = `10.0.${Math.floor(rnd() * 8)}.${1 + Math.floor(rnd() * 250)}`;
  out.push(`${new Date(t).toISOString()} ${ip} ${method} ${path} ${status} ${ms}`);
}
process.stdout.write(out.join("\n") + "\n");
