# Freshness fixture for the `code.*` tests (draht-dev/ader#22)

`src/api.ts` alone; `graph.json` is `draht-tools kg build` run in a directory holding just that
file. The tests add files around it and compare ader's staleness check with what kg would index.
