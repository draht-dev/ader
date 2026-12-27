# T9 fixture for the `code.*` tests (draht-dev/ader#22)

- `src/`, `test/`: the T9 workdir of `evals/spike0` (`prepare.sh T9-dead-exports <dir>`: `base/` plus
  `lib/t9-gen.mjs write`), unchanged.
- `graph.json`: `draht-tools kg build` run in that workdir (862 nodes, 2862 edges; the full file was
  989,308 bytes, sha256 96b83119315b8020d021bfbcea91c119af58f076591c173e2cddf949b737f7bb), reduced
  with `node ../project-graph.mjs` to the fields the adapter reads and minified (484 KB). Nothing the
  adapter reads is changed: the tests give the same answers on the full file. The tests copy it to
  `.planning/codebase/graph.json`.
- `answer.txt`: `node evals/spike0/lib/t9-gen.mjs answer`, the reference answer (36 lines).

To regenerate after a change of the graph format: rebuild the workdir as above, run
`draht-tools kg build` in it and project the `.planning/codebase/graph.json` it writes.
