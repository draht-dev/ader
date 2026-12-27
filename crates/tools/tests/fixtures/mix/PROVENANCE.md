# Mixed fixture for the `code.*` tests (draht-dev/ader#22)

Hand-written TypeScript/JavaScript/Go files in `src/`, one per graph gap the tests cover:
`lib.ts` (export list with an alias, an unexported function, a class), `other.ts` (same name as
`lib.ts:dup`), `impl.ts` + `named.ts` (named re-export, one name aliased), `impl2.ts` + `star.ts`
(`export *`), `nsTarget.ts` + `ns.ts` (`import * as`), `lazy.ts` + `dyn.ts` (`import()`),
`overload.ts` (overloads), `legacy.js` (CommonJS), `util.go` (another language), `main.ts`.

`graph.json` is `draht-tools kg build` run in a directory holding `src/`, unchanged (it is written
to `.planning/codebase/graph.json`; the tests copy it there).
sha256 60fb815aa81032f5eb446266dfd7d36440097bb139c5f361348345f8dabcd302
