# T9 fixture for the `code.*` tests (draht-dev/ader#22)

- `src/`, `test/`: the T9 workdir of `evals/spike0` (`prepare.sh T9-dead-exports <dir>`: `base/` plus
  `lib/t9-gen.mjs write`), unchanged.
- `graph.json`: `draht-tools kg build` run in that workdir, unchanged (it is written to
  `.planning/codebase/graph.json`; the tests copy it there). 862 nodes, 2862 edges.
  sha256 96b83119315b8020d021bfbcea91c119af58f076591c173e2cddf949b737f7bb
- `answer.txt`: `node evals/spike0/lib/t9-gen.mjs answer`, the reference answer (36 lines).

To regenerate after a change of the graph format: rebuild the workdir as above, run
`draht-tools kg build` in it and copy `.planning/codebase/graph.json` here.
