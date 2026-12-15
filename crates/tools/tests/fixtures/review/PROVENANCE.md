# Review fixture for the `code.*` tests (draht-dev/ader#22)

One directory per scenario of the review findings, all in one project:
`f2` default imports, `f3` two re-export statements from one module, `f4` namespace and
`require` forms, `f5` comments, templates and multi-line lists, `f6` `export *`, `f7` repeated calls,
`f7c` a re-export cycle, `public/` + `internal/` the `allow.read` roots, `f10` one name declared
twice, `f11` names that a redactor lengthens.

`graph.json` is `draht-tools kg build` run in a directory holding exactly these directories,
unchanged (it is written to `.planning/codebase/graph.json`; the tests copy it there).

`f11/names.ts` has eight names that a redactor lengthens and one padding name, and its graph was rebuilt
for that (the status `unreferenced` is longer than the old one, which pushed the result over 1 KB).
