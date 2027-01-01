# Compare settings across services, examples and deployments

Four services read environment variables, each has an `.env.example`, and two deployments set them. They have drifted
apart. Every answer needs all the files at once.

```sh
ader -p "Compare the environment variables the services read with their .env.example and with both files in deploy/. Write drift.md, the production problems first."
```

**What you should get:** two variables that production does not set, one for billing and one for web. One typo in staging
(`INDEX_SHARD`). One variable nobody reads any more (`SENDGRID_KEY`), and gaps in two `.env.example` files.

**Permissions:** reads the project, writes `drift.md`, starts nothing. Real `.env` files stay closed
[by default](../../docs/budgets.md#env-files), so you can try this on a project that has them.

A script for it can look like this:

```js
const { entries } = await tools.fs.list({ path: "services", recursive: true });
const used = {}, example = {};
await Promise.all(entries.filter((entry) => entry.type === "file").map(async ({ path }) => {
  const service = path.split("/")[1];
  const text = await tools.fs.read({ path });
  if (path.endsWith(".env.example")) {
    example[service] = [...text.matchAll(/^(\w+)=/gm)].map((match) => match[1]);
  } else {
    const names = [...text.matchAll(/process\.env(?:\.(\w+)|\["(\w+)"\])/g)].map((match) => match[1] ?? match[2]);
    const picked = [...text.matchAll(/\{([^}]*)\} = process\.env;/g)].flatMap((match) => match[1].split(","));
    (used[service] ??= []).push(...names, ...picked.map((name) => name.trim()));
  }
}));
const missing = (from, all = []) => from.filter((name) => !all.includes(name));
const found = [];
for (const place of ["production", "staging"]) {
  const text = await tools.fs.read({ path: `deploy/${place}.yaml` });
  for (const block of text.split(/^  (?=\w+:$)/m).slice(1)) {
    const service = block.split(":")[0];
    const set = [...block.matchAll(/^ {6}(\w+):/gm)].map((match) => match[1]);
    found.push(...missing(used[service], set).map((name) => `${place}: ${service} needs ${name}, which is not set`));
    found.push(...missing(set, used[service]).map((name) => `${place}: ${name} is set, but ${service} does not read it`));
  }
}
for (const service in used) {
  found.push(...missing(used[service], example[service]).map((name) => `.env.example of ${service}: ${name} is missing`));
  found.push(...missing(example[service], used[service]).map((name) => `.env.example of ${service}: ${name} is not read`));
}
await tools.fs.write({ path: "drift.md", content: `# Drift\n\n${found.map((line) => `- ${line}`).join("\n")}\n` });
return found;
```
