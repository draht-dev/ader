# Round-3 fixtures for the `code.*` tests (draht-dev/ader#22)

Each `graph.json` is `draht-tools kg build --quiet` run over a copy of its directory (without the
`graph.json` and this file), unchanged; the tests copy the sources and put the graph at
`.planning/codebase/graph.json`.

| directory | what it holds |
| --- | --- |
| `e` | `export const a=1, b=41` and two functions on one line: kg keeps `a` and `p` and drops `b` and `q` |
| `f` | CommonJS export shapes that are not `exports.x =`: `Object.assign(exports, ...)`, `Object.defineProperty(exports, ...)`, `const e = exports` |
