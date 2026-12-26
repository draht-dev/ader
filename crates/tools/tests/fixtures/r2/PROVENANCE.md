# Round-2 review fixtures for the `code.*` tests (draht-dev/ader#22)

One directory per reproduction of the second review (`review-22-7ca974d`), each a small project. Every
`graph.json` is `draht-tools kg build --quiet` run over a copy of its directory (without the `graph.json`
and this file), unchanged; the tests copy the sources and put the graph at `.planning/codebase/graph.json`.
Some projects are completed by the test, as noted; the graph was built from the completed project.

| directory | finding | what it holds |
| --- | --- | --- |
| `f2` | 2 | `lib.ts`; the test writes `deep.ts` (`const t = ` + 120,000 x `` `${ `` + `1` + 120,000 x `` }` `` + an import of `foo`); the graph is from that file |
| `f3` | 3 | `import{foo}from"./lib";` (kg has no edge), a non-ASCII alias, a quoted export name |
| `f4a` `f4b` | 4 | root `index.ts` imported as `"."` by default and as `import * as ns` |
| `f4c` | 4 | `lib.ts` and `lib/index.ts`, imported as `"./lib.ts"` |
| `f4d` | 4 | `lib.ts` and `lib.json`, imported as `"./lib.json"` |
| `f5/a` `f5/b` `f5/c` | 5 | `import("./lib", {})`, `import("./lib",)`, `require("./lib",)` |
| `f6/jsx` `f6/tsx` | 6 | an apostrophe in JSX text before a default import |
| `f6/rx` `f6/rxt` | 6 | a regular expression with quotes after `await` and inside a template interpolation |
| `f6/text` | 6 | JSX text that reads `export * from "./lib"` |
| `f7a` | 7 | built in a git checkout with `b/` in `.gitignore`; `b/use.ts` imports `a/lib.ts:foo` |
| `f7b` | 7 | `lib.ts` alone; the test copies an importer in with an old mtime |
| `f7c` | 7 | `package.json` `exports` `./a.ts`; `a.ts` and `b.ts` both export `foo` |
| `f8a` | 8 | `lib.ts`; the test writes a 2,000,054-byte `use.ts` that kg leaves out |
| `f8b` | 8 | `foo-bar.ts` and `foo_bar.ts`, one node id in kg |
| `f9` | 9 | declarations on the line of an exported one (kg keeps only the first on a line) |
| `f10/a` `f10/b` | 10 | a default through two barrels, `export { foo as default } from` |
| `f10/c` | 10 | two named imports of one symbol |
| `f10/d` | 10 | `export *` and an explicit re-export of one name, re-exported again |
| `f11` | 11 | a package import and a relative import in one file |
| `guard` | B | a regular expression after `)` and `import{foo}from"./lib";`: neither kg nor the reader sees the import |
| `one-id` | a real monorepo | `const worker` in `bench.ts` and the file `bench.worker.ts` have one id, so the graph lacks the file; the call of `make()` in `go.js` ends at the file `make.js` |
| `shared/names` | integration | Two files and their identically named exports merge. Only the second is imported. |
| `shared/api` | integration | The file `src/api/users.ts` has the id of `src/api.ts:users`. Its importers use a relative path and a package name. |
| `shared/package` | integration | One package import with two possible files for the edge. |
| `shared/merged` | integration | `a/b.ts:c_d` and `a/b_c.ts:d` share a symbol id. |
| `shared/module` | integration | A CommonJS module call ends at the id of another file's function. |

The `shared/` graphs were built with `DRAHT_GRAPH_ENGINE=js` after `git init -q`. The limit tests use
`shared/names` with padding or extra files added by the test.

The 2,000,054-byte file of `f8a` is `import { foo } from "./lib"\nexport const x = foo\n// ` followed by
`x` up to the size and a newline; `f2`'s is built as in `code_deep.rs`.

Findings 1 and 12 use the `review` fixture of round one.
