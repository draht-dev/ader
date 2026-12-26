// Walk the reverse runtime graph once. Compute every version before fixing any pin.
import { mkdirSync, readdirSync, readFileSync } from "node:fs";
import { answer } from "./task-json.mjs";

const [mode, dir] = process.argv.slice(2);
const seeds = JSON.parse(readFileSync(dir + "/changes.json"));
const reverse = new Map(), packages = new Map();
for (const file of readdirSync(dir + "/manifests")) {
  const pkg = JSON.parse(readFileSync(dir + "/manifests/" + file));
  if (pkg.frozen) continue;
  packages.set(pkg.name, pkg);
  for (const dep of Object.keys(pkg.dependencies)) {
    if (!reverse.has(dep)) reverse.set(dep, []);
    reverse.get(dep).push(pkg.name);
  }
}
const versions = new Map();
const queue = [...seeds];
while (queue.length) {
  const name = queue.pop();
  if (versions.has(name)) continue;
  const { version } = packages.get(name);
  versions.set(name, version.replace(/\d+$/, patch => String(Number(patch) + 1)));
  queue.push(...(reverse.get(name) ?? []));
}
for (const [name, version] of versions) {
  const pkg = packages.get(name);
  pkg.version = version;
  for (const dep of Object.keys(pkg.dependencies)) {
    if (mode === "direct-pins" && !seeds.includes(dep)) continue;
    if (versions.has(dep)) pkg.dependencies[dep] = versions.get(dep);
  }
  answer(mode, "manifests/" + name + ".json", pkg);
}
if (mode !== "check") mkdirSync("out", { recursive: true });
answer(mode, "out/releases.json", Object.fromEntries(versions));
