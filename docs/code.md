# Code graph freshness

`tools.code.exports`, `tools.code.references` and `tools.code.importers` compare project inputs with
the modification time of the graph itself. Regenerating `KG_REPORT.md` does not refresh the graph.
After a `graph_stale` error, run `draht-tools kg build`. If a successful build leaves the graph
unchanged, touch the graph file named in the hint.

The graph lists source files but omits configuration files. If a config named by `extends`
is missing beside the graph, regenerating the report cannot clear the stale warning. For
configs no other file names, a directory edit newer than every remaining file can indicate
a deletion. Removing an unrelated file can therefore require a rebuild, and a later addition
in the same directory can hide an earlier deletion.

If Git starts ignoring an importer or stops tracking it while it remains on disk, the graph can
still list that importer and report the symbol as `used` until the next build. Conversely, the
file walk can flag a source excluded only by a custom Git excludes file as missing from the graph.

`git add -f` can add an ignored importer without editing any source or ignore file. A newer Git
index therefore triggers `graph_stale`, even when Git rewrote the index for an unrelated reason.
