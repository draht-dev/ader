# Change a function and its 18 callers in one go

`formatPrice(amount, currency, cents)` is hard to read at the call. It shall take an options object. Eighteen pages call
it, some over several lines, one with variables, and a few comments only mention it.

```sh
ader trust   # the tests need node
ader -p "Change formatPrice to formatPrice(amount, { currency, cents }) and update all callers. Run the tests."
```

**What you should get:** 19 changed files and 18 passing tests after one or two scripts, instead of one edit per file.

**Permissions:** writes `src`, runs `node`. The tests stay as they are, so they show whether the pages still work.

A script for it can look like this:

```js
const { entries } = await tools.fs.list({ path: "src/pages" });
// The last two arguments never hold a comma, the first one can.
const call = /formatPrice\(([\s\S]*?),\s*("\w+"|\w+),\s*(\w+),?\s*\)/g;
const option = (name, value) => (name === value ? name : `${name}: ${value}`);
const changed = [];
for (const { path } of entries) {
  const before = await tools.fs.read({ path });
  const after = before.replace(call, (_, amount, currency, cents) =>
    `formatPrice(${amount.trim()}, { ${option("currency", currency)}, ${option("cents", cents)} })`);
  if (after === before) throw new Error(`no call found in ${path}`);
  await tools.fs.write({ path, content: after });
  changed.push(path);
}
const price = await tools.fs.read({ path: "src/price.mjs" });
await tools.fs.write({
  path: "src/price.mjs",
  content: price
    .replace("(amount, currency, cents) {", "(amount, { currency, cents }) {")
    .replace('formatPrice(1250, "EUR", true)', 'formatPrice(1250, { currency: "EUR", cents: true })'),
});
const tests = await tools.exec({ cmd: "node", args: ["--test"] });
return { changed: changed.length, code: tests.code, tests: tests.stdout.match(/(pass|fail) \d+/g) };
```
