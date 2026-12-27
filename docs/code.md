# Code graph: `tools.code.*`

When a project has a code graph, scripts get three functions for questions that otherwise take a loop of text
searches. The prompt then also tells the model to call them before it searches the text itself. Without a graph the
functions do not exist, and the prompt is the same as without the feature.

## Build a graph

`draht-tools` is a separate command-line tool that maps the relationships between files and symbols.
It comes with the npm package `@draht/coding-agent`. ader only reads the graph.

Install the package once with npm. This is the version tested with ader, using Node.js 24.24.0.

```sh
npm install --global @draht/coding-agent@2026.12.25-1
```

In the project root, build the graph **before** starting an ader task.

```sh
draht-tools kg build
```

The command writes `.planning/codebase/graph.json`. To read another graph, set
[`code.graph`](reference.md#code-graph) in `ader.toml`. The file must be inside `allow.read`.

## The functions

| Call | Answer |
| --- | --- |
| `code.exports({ unreferenced?, file? })` | The exports of the TypeScript and JavaScript files, each with a `status`: `used`, `unreferenced` or `uncertain`. `unreferenced: true` keeps the unreferenced ones, `false` the used ones. `file` is one file or a directory. `.` and `./` select the whole project. |
| `code.references({ symbol })` | Every import, call, instantiation, subclass and re-export of one symbol, through barrel files. `incomplete: ["repeated_calls"]` means the graph keeps one call per calling function. `incomplete: ["calls"]` means the declaration has no graph node, so calls cannot be listed. |
| `code.importers({ file })` | The files that import, re-export or `import()` one file. |

A symbol is always `file:name`, for example `src/a.ts:parse`. A bare name is an error whose hint lists the addresses of
that name.

Only files inside `allow.read` exist for these functions. No answer, hint or error names another one.

## `unreferenced` is evidence, not proof

It says that no reference was found in the graph and in the sources that ader parsed. Search for the name before you
delete anything. These uses are not seen:

- path aliases (`paths` in `tsconfig.json`), symlinked or workspace packages, a package's `main` or `exports`;
- `require` and `import()` with an argument that is not a string literal, and some JSDoc imports;
- Vue, Svelte and Astro files, and exports that a framework calls by their name;
- files that Git ignores, including one added with `git add -f` until the next build, and files outside `allow.read`;
- a `tsconfig.json` that extends a package or an unreadable file, and `.d` specifiers of declarations with a suffix.

An export is `uncertain` instead when ader can tell that it does not know. `uncertain` in the answer lists the files
with their reasons:

| Reason | Meaning |
| --- | --- |
| `dynamic_import`, `namespace_import` | A file takes the module as a whole: `import()`, `require`, `import * as`. |
| `unresolved_import`, `ambiguous_import` | A file imports a package, alias or path that may be this file. |
| `importer_unparsed` | A file that may import this one could not be parsed. |
| `graph_edge` | The graph links the two files, and no statement in the source explains why. |
| `name_mentioned` | The name appears in a file that may reach this one. `at` is the first place. |
| `coverage_incomplete` | The scan missed files or directories. See `coverage`. |
| `parse_error`, `unparsed_exports` | This file cannot be parsed, or it has exports whose names cannot be told. |

`coverage` is `{ complete: true }` or `{ complete: false, reasons: [{ reason, files }] }`.

| Reason | What `files` counts |
| --- | --- |
| `unreadable_files` | Scripts and naming inputs outside `allow.read`. |
| `unreadable_directories` | Directories the project walk could not read. Their names are omitted. |
| `unindexed_files` | Skipped scripts over 2,000,000 UTF-16 units or missing from a project with more than 20,000 indexable files. All indexable paths count toward the file limit, including paths outside `allow.read`. |
| `shared_id` | In `importers`, distinct importing files with an edge that could refer to several files. |

`skipped` counts CommonJS files and other languages, for which there is no `status`.

## When graph ids coincide

The builder can give `foo-bar.ts` and `foo_bar.ts` the same id. Even a function such as `src/api.ts:users`
can share an id with `src/api/users.ts`. ader reads each script it can identify. An import edge with just
one possible file goes to that file. When several files share the id, the import statement in the source
decides. If ader cannot place it, `importers` leaves it out and counts the gap under `shared_id`.
The possible targets report `graph_edge` under `uncertain`.

For a symbol affected by a shared id, a use from a different file needs an import path to the
declaration, directly or through re-exports. A call has a `from` address only when the caller belongs to
the file of the statement. A shared id can still hide which symbol was called if the caller imports both files.

## When the graph is out of date

Every call checks the project against the graph. A source that was added, removed or changed since the build is a
`graph_stale` error that names the files. Run `draht-tools kg build` again. It does not write the graph when nothing in
it changed; then `touch` the graph file, as the hint says.

Content decides, not the time alone. ader keeps a hash of each source it read in `.ader/code-seen.json`, so a `git
commit`, `touch`, `chmod` or a switch to another branch and back is no change. A source that ader had not read before
it was touched counts as changed.

The check includes source paths recorded only on symbols or edges, even when the walk skips them.
If a merge erased every mention of a path and ader has never seen it, the graph alone cannot reveal
that the file was removed.

Settings that decide how imports resolve (`package.json`, `tsconfig.json`, `jsconfig.json`, ignore files) are read on
each call and need no new graph.

## Limits

ader reads a graph of at most 256 MiB and sources of at most 8,000,000 bytes. `budget.max_file_kb` does not apply: it
limits what a script may read, and these files go to ader alone. The first call of a task reads the whole project.
Measured with 4,411 sources and a graph of 80 MB: 4 seconds and 224 MiB of memory for the first call, 0.1 seconds for the
next.

An answer is never cut. If it does not fit into `hooks.truncate_kb`, the call fails and the hint says how to ask for less.

The parser runs in a process of its own, without environment variables. A file that crashes it is reported as
`parse_error`, and the others are still answered. The process ends with the call, at the deadline and on Ctrl+C.

## Errors

A `CodeError` has a `code` and a `hint`: `graph_missing`, `graph_stale`, `graph_invalid`, `unknown_file`,
`unknown_symbol`, `bad_symbol`, `ambiguous_symbol` (several declarations have that name), `unsupported` (not TypeScript or
JavaScript), `source_unreadable`, `config_chain_too_large`, `parser_failed`, `parser_unavailable`.
