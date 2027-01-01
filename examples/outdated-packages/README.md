# Check packages against a web API

Twelve pinned packages. A script asks the npm registry for all of them at the same time and returns one line each. The
twelve answers never reach the model.

```sh
ader trust   # the network has to be allowed: one host
ader -p "Compare package.json with the newest versions on registry.npmjs.org. Write outdated.md with a table, major updates first."
```

**What you should get:** a table with the pinned and the newest version, and the kind of step between them.

**Permissions:** reads `package.json`, writes `outdated.md`, reaches `registry.npmjs.org` and no other host. Starts nothing.

A script for it can look like this:

```js
const { dependencies, devDependencies } = JSON.parse(await tools.fs.read({ path: "package.json" }));
const pinned = Object.entries({ ...dependencies, ...devDependencies });
const rows = await Promise.all(pinned.map(async ([name, version]) => {
  const answer = await tools.net.fetch({ url: `https://registry.npmjs.org/${name}/latest` });
  if (answer.status !== 200) throw new Error(`${name}: ${answer.status}`);
  const newest = JSON.parse(answer.body).version;
  const [old, now] = [version, newest].map((text) => text.split(".").map(Number));
  const step = old.findIndex((part, i) => part !== now[i]);
  return { name, version, newest, step: step < 0 ? 3 : step };
}));
rows.sort((a, b) => a.step - b.step || a.name.localeCompare(b.name));
const kinds = ["major", "minor", "patch", "up to date"];
const lines = rows.map((row) => `| ${row.name} | ${row.version} | ${row.newest} | ${kinds[row.step]} |`);
await tools.fs.write({
  path: "outdated.md",
  content: `| Package | Pinned | Newest | Step |\n|---|---|---|---|\n${lines.join("\n")}\n`,
});
return lines;
```
