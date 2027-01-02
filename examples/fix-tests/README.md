# Run tests, fix, run again

Four small modules, each with one bug, and twelve tests. A script can run the tests and return just the failures with the
source they point to, so the model sees what matters and nothing else.

```sh
ader trust   # the tests need node
ader -p "Make the tests pass. Fix the cause in src and tell me what each bug was."
```

**What you should get:** four small changes in `src` and twelve passing tests.

**Permissions:** writes `src`, runs `node` at most 20 times. ader cannot make a test pass by changing it.

A script for the first look can be this:

```js
const run = await tools.exec({ cmd: "node", args: ["--test", "--test-reporter=tap"] });
const failures = [...run.stdout.matchAll(/^ *not ok \d+ - (.+)$/gm)].map((match) => match[1]);
const { entries } = await tools.fs.list({ path: "src" });
const sources = await Promise.all(entries.map(({ path }) => tools.fs.read({ path })));
return { code: run.code, failures, sources };
```
