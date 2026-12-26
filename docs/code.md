# Code graph freshness

`tools.code.exports`, `tools.code.references` and `tools.code.importers` compare project inputs with
the modification time of the graph itself. Regenerating `KG_REPORT.md` does not refresh the graph.
After a `graph_stale` error, run `draht-tools kg build`. If a successful build leaves the graph
unchanged, touch the graph file named in the hint.

If Git starts ignoring an importer or stops tracking it while it remains on disk, the graph can
still list that importer and report the symbol as `used` until the next build. Conversely, the
file walk can flag a source excluded only by a custom Git excludes file as missing from the graph.
