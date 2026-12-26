// Interleaved rings. Propagation stops at frozen packages, except where a second edge
// reaches around one. Names and file order have no topological significance.
import { mkdirSync, writeFileSync } from "node:fs";
const name = i => "pkg-" + ((i * 47 + 11) % 120);
const version = i => "1." + (i % 7) + "." + (i * 11 % 31);
const pins = ids => Object.fromEntries(ids.map(i => [name(i), version(i)]));
mkdirSync("manifests");
writeFileSync("changes.json", JSON.stringify([name(1), name(42), name(83)]) + "\n");
for (let i = 0; i < 120; i++) {
  const deps = [i % 20 ? i - 1 : i + 19];
  if (i % 13 === 0) deps.push((i + 27) % 120);
  const pkg = { name: name(i), version: version(i), frozen: i % 23 === 7,
    dependencies: pins(deps), devDependencies: pins([(i + 1) % 120, 1]),
    metadata: { version: version(i), dependencies: pins(deps) } };
  writeFileSync("manifests/" + pkg.name + ".json", JSON.stringify(pkg, null, i % 3 ? 0 : 2) + "\n");
}
