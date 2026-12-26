# Code graph freshness

Each `tools.code.*` call checks for added, missing or changed sources. A newer source still
matches the graph if its contents match the hash saved in `.ader/code-seen.json`. On
`graph_stale`, run `draht-tools kg build`. If it leaves the graph untouched, follow the hint
to touch the graph file. Updating `KG_REPORT.md` alone has no effect.

Ader reads current configs and ignore rules on each call. It rebuilds the import index when
a setting affects resolution or a path the resolver checked appears, disappears or changes kind.

`unreferenced` means the graph found no reference. Verify before deleting.

- Ader may miss files that Git ignores, including importers added with `git add -f` until
  the next build. A listed importer that Git starts ignoring can still count as a user.
- Other gaps include path aliases, symlinked or workspace packages, package entry points,
  unreadable or package `extends`, suffixed declarations with `.d` specifiers, nonliteral
  imports, some JSDoc imports, Vue or Svelte files, and code outside `allow.read`.
