# ader

A fast, minimal coding-agent harness in Rust. The model sees exactly **one tool:
`codemode`**. It writes JavaScript that runs in a capability-free sandbox and
reaches the outside world only through the host functions the project allows in
`ader.toml` (`fs.read`, `fs.write`, `fs.list`, `fs.rename`, `fs.remove`, `exec`). There
are no separate read, write, edit or bash tools.

ader is a standalone product. It stays compatible with
[draht](https://github.com/draht-dev/draht) where that is cheap: a draht-style
`--mode rpc`, reading `.draht/router.json` and `.draht/mcp.json`, and shared
codemode conformance fixtures.

> Status: M2 in progress. Plan, scope and milestones:
> [draht-dev/ops#198](https://github.com/draht-dev/ops/issues/198).
> Work is tracked in this repo's issues and milestones (M1 to M4).

## Planned v0.1

- One static binary (Linux x86_64/arm64 musl, macOS arm64), millisecond start, small RSS
- Modes: `ader -p "<task>"`, `--mode json`, `--mode rpc`, a simple line REPL (no TUI in v0.1)
- Providers: Anthropic and OpenAI-compatible, API keys from the environment only
- Script boundary: `rquickjs`, limits on memory, time and output
- Tool boundary: Landlock + seccomp on Linux, bubblewrap fallback
- Built-in hooks and budgets, typed violations reported back to the model
- Prompt caching by design: byte-stable prefix, append-only history
- No telemetry

## Modes and configuration

- `ader -p "<task>"` prints the final answer; `--mode json` streams one JSON event per line;
  `--mode rpc` takes JSONL commands on stdin. Event schema and RPC protocol:
  [docs/events.md](docs/events.md).
- A global `~/.config/ader/ader.toml` sets rules the project `ader.toml` may only narrow:
  [docs/config.md](docs/config.md).

## Install

The repository is private for now, so releases need authentication. With the
[GitHub CLI](https://cli.github.com) logged in:

```sh
set -e
gh release download v0.1.0 -R draht-dev/ader -p 'ader-*' -p SHA256SUMS -D ader-dl
ADER_RELEASE_BASE_URL=file://$PWD/ader-dl sh install.sh 0.1.0   # install.sh from a checkout
```

Once the repository is public, one line does it (`-f` makes a 404 fail instead of running an
error page; the `--proto` flags keep the bootstrap on HTTPS, as the installer does itself):

```sh
curl --proto '=https' --proto-redir '=https' --tlsv1.2 -fsSL \
  https://github.com/draht-dev/ader/releases/latest/download/install.sh | sh
```

The installer verifies the SHA-256 checksum and installs `ader` to `~/.local/bin`
(`ADER_INSTALL_DIR` changes that; it never uses sudo). Pass a version to pin it:
`sh install.sh 0.1.0`. Builds: Linux x86_64 and arm64 (static musl) and macOS arm64.
Details: [docs/release.md](docs/release.md).

## Tool discovery

Every tool a task can call is in one catalog, built when the task starts: the built-in
functions plus any namespace a later slice registers (`tools.mcp.<server>.<tool>`,
`tools.code.*`). The same catalog renders the TypeScript declarations in the cached prompt,
answers `api()` and decides what a script can call. It is sorted and immutable, so the prompt
prefix is byte-identical for the same tools, whatever order they were registered in and
whatever order their schema keys have.

Inside a `codemode` script, `api()` lists the callable names. `await api(...)` answers in
TypeScript, one argument per question:

- `api("fs.read", "exec")`: tools by name, with their whole description. A bare name
  (`read`) or a server's own name (`github.list_issues` for `mcp.github.list_issues`) works
  if it names tools; case, `/` and `__` instead of `.` are accepted.
- `api("fs")`: a namespace, with signatures; a large one (over about 6000 characters) comes
  as an index of tool names to look up.
- `api({ query: "what you want to do", namespace?, limit? })`: a search ranked by name,
  description, parameters and namespace text. The best two hits come as signatures, the rest
  as one line each. `api({ namespace: "fs" })` is the same as `api("fs")`.

Looking a function up doesn't run it or grant permission.

Built-in names (`exec`, `fs.*`) and the discovery global are reserved: a server or tool that
would take one is renamed (`exec_2`), never the built-in. Tools from other sources run
through the same hook pipeline as built-ins (policy, budget, redaction, truncation, audit).
Queries are limited to 1024 bytes and 32 terms, and `api()` stops at the script deadline.

`budget.declaration_tokens` in `ader.toml` controls how many TypeScript declarations
appear up front (default `1200`, estimated at four characters per token), cheapest first
and rotating among namespaces. The tools left out are named in an index (a namespace with
many of them as `mcp.github.* (300 tools)`). Set it to `0` to keep only that index and the
runtime types. The index and runtime types are outside this estimate. `budget.tokens` still
counts actual usage across the whole task.

### Limits on tool metadata and results

A server's tool metadata and results are untrusted, so they are bounded once, where they enter,
and everything downstream only sees bounded data. When the catalog is built:

| What | Limit |
| --- | --- |
| Description of a tool, an overload, a schema node (`description`) or a namespace | 4 KiB (`MAX_DESCRIPTION_BYTES`) |
| Instructions of a namespace | 16 KiB (`MAX_INSTRUCTIONS_BYTES`) |
| All of those texts of one catalog together | 8 MiB (`MAX_CATALOG_TEXT_BYTES`); later texts are dropped |
| Nesting of a schema | 64 levels (`MAX_SCHEMA_DEPTH`) |

Longer text is cut on a character boundary and ends with `… [truncated]`. The task's secrets
are replaced first, so a cut never leaves part of one; a catalog built without them keeps its
texts whole until it is sanitized for the task. The last step before anything leaves the host
(to the model, a script or the audit log) is redaction, then the size cap: one `api()` answer
is at most 64 KiB (UTF-16 code units) after redaction, and a cut answer ends with the
truncation marker, which the host adds after redaction. The audit line is redacted as a whole,
`result_bytes` and `duration_ms` included. A provider's own `full_output` key is dropped when a
result is cut; only the host sets it.

At run time, a provider result is cut to `hooks.truncate_kb`; its full text goes to a spill file
only while the task's spill budget (256 MiB, shared with `exec` output) has room, else it is cut
without `full_output`. A result is dropped, and a partial spill file deleted, when the script's
deadline passes or the task is cancelled. A spill's budget is given back only when its bytes are
provably gone: ader keeps the file open, unlinks the name only while it still refers to that
file, and refunds only when no link is left, so a hard link, a rename or a move keeps the bytes
charged. The task's spill directory is scratch
space: whatever is in it is removed when the task ends, and nothing outside it is touched.

Threat model of that removal: it defends against anything a script can do to the project tree
under the sandbox, which is renaming, replacing with links, changing permissions and building deep
trees. A sandboxed script cannot make mounts (bwrap's mounts stay in its own namespace, and the
Landlock backend's seccomp filter denies `mount` and `unshare`); with the sandbox backend `off` a
script can do anything anyway. The mount checks below are therefore defense in depth, not the
primary boundary. The guarantee, exactly:

- The project root is opened once when the task begins and that descriptor is held. Spill
  directories and files are made relative to it, never by path, and the removal starts from it and
  never resolves the project's path again, so renaming the project and putting a link in its place
  leads nowhere. `.ader`, `tmp` and the task directory are opened relative to it with
  `O_NOFOLLOW`, and everything is removed by `unlinkat` relative to descriptors. Without a root
  descriptor no spill file is made.
- No link is followed: a link inside is removed as a link and its target is untouched. A link, a
  missing directory or another file system at `.ader`, `tmp` or the task directory means nothing
  is removed, and that is reported, because the task's files are still somewhere.
- It stays on the project's file system and mount, like `rm --one-file-system`: every opened
  directory (checked on the descriptor, before any `chmod`, `unlink` or descent) is compared with
  the project root's device and, on Linux 5.8 and later, mount id; a mismatch is reported and
  nothing at or below it is changed or removed. Elsewhere only the device is compared and a
  same-device bind mount cannot be recognized.
- The task directory is the one that was opened, not whatever has its name now: the held
  descriptor's device and inode must match when it is opened, and the name is looked at once more
  just before the final `rmdir`, and the `rmdir` is made only when that look confirms it: a
  directory that took the name, or a look that fails, leaves the name alone and is reported. One
  window remains, between that look and the `rmdir` itself, and only a directory that is empty
  at that moment is removed in it. A task directory whose identity cannot be read is not touched.
- The audit log is written through the same held root. A project root that cannot be opened as a
  descriptor (no read permission) gets no audit log for the run, with one warning, rather than
  one written by path into whatever has replaced the project.
- Directories more than 256 levels below the task directory (its children are level 1; level 256
  is removed, 257 is not) are left exactly as they are, with no `chmod` and no descent, and
  reported once per subtree; the task directory then stays, and so does the shared `tmp`.
- Directories the user cannot read or write (a program's `chmod 0500` or `0000`) are made
  accessible to their owner first, through a pinned descriptor that was checked to be on the
  project's mount (Linux only; elsewhere a directory that cannot be opened is reported).
- Whatever is left, for any of these reasons, is reported once, with a shortened path (first and
  last component and how many lie between; long names by their length) and with registered
  secrets redacted: as one `@cleanup` line in the audit log, which is opened relative to the held
  project root, only after `.ader` and the log file are checked to be on the project's device and mount, and never created by path, or on stderr when there is no log, it is full,
  unusable, not yet created, on another mount, or the line does not fit an entry. A script's
  output that cannot be kept because its spill directory or the project root cannot be used (no
  descriptor, no file; nothing is made by name) is reported the same way, once.
Numbers that spell a registered secret, in either the
JSON or the JavaScript rendering, are redacted in results, in the audit log and in the generated
`omitted_bytes`.

A script that runs out of memory is reported as `Memory` (`MemoryLimit`) when the runtime raises
its out-of-memory error. Inside a promise job QuickJS can instead throw `null` and leave the
script's main promise pending. While that exception is pending ader tries one allocation of
64 KiB (once per such exception, and never again after it has failed); if it fails the run stops
and is reported as `Memory`. This is best effort: a failure that left room before the probe keeps
the older error (`never finished` or `threw a non-Error value`), and a script that throws `null`
on purpose while fewer than 64 KiB are free can be reported as `Memory`.

A provider declares how its tools touch the project (`ToolProvider::project_access`): `None`
(pure metadata such as discovery; no lock), `Read` (the shared project lock, like `fs.read`) or
`Write` (the exclusive lock, like `fs.write` and `exec`). The host holds that lock from before the
provider's policy check until the call is complete, so a writing provider waits for a running
`exec` and built-in writes wait for it. A provider that declares less than it does is not protected.
The lock is process-local: another `ader` process or an editor on the same tree is not excluded.
No provider body starts once the deadline has passed, the task is cancelled or the script has ended.

## Code graph (`tools.code.*`)

When the project has a code graph, scripts get three functions for questions that otherwise cost
a grep loop. Without a graph the namespace does not exist and the prompt prefix is byte-identical
to a build without the feature (tested).

| Call | Returns |
| --- | --- |
| `code.exports({ unreferenced?, file? })` | `{ exports: [{ symbol, kind, line, status, reason?, at? }], uncertain, skipped, coverage }`. `status` is `used`, `unreferenced` or `uncertain` (with a `reason`, and `at`: `file:line` of a mention); `unreferenced: true` keeps `unreferenced`, `false` keeps `used`. `file` is one file or a directory. `kind` is the keyword that declares the symbol (`const`, `let`, `var`, `function`, `class`, `interface`, `type`, `enum`, `namespace`; `alias` for `export import a = b.c`, `expression` for an `export default` that holds an expression), not the graph's `function` or `symbol`. |
| `code.references({ symbol })` | the imports (default imports too), calls, instantiations, subclasses and re-exports of one symbol that the graph and the sources show (barrels followed), plus `uncertain` importers and `incomplete`: `["repeated_calls"]` when the graph's one-call-per-function rule means further calls may be missing, else `[]` |
| `code.importers({ file })` | the files that import, re-export or `import()` one file, found by the graph's edges and by the statements read from the sources (the resolution `code.exports` uses); path aliases and symlinked packages are not followed |

Every result carries `coverage`: `{ complete: true }`, or `{ complete: false, reasons: [{ reason, files }] }` with `unreadable_files` (script files of the project outside `allow.read`) and `unindexed_files` (readable script files the graph lacks: `draht-tools kg build` silently leaves out a file of more than 2,000,000 characters and one whose normalized path is another's). Files are counted, never named. Answers cover the readable files only.

**`unreferenced` is evidence, not proof.** It says that no reference to the export was found in the graph ader built and the sources that were analysed, and a static analysis of JavaScript cannot say more. ader's own resolver does not grow to cover what a language server resolves: the blind spots below, and a package or unreadable `extends` (the `moduleSuffixes` are then unknown), a `.d` specifier with suffixed declarations and a JSDoc import (a multi-line `import(`, `@import`) are not followed, so an `unreferenced` export is to be checked before it is deleted. Known blind spots: tsconfig `paths` aliases, symlinked or workspace packages, `require` or `import()` with a specifier that is not a string literal, escaped identifiers, a package `main` in a subfolder, files that are not JavaScript or TypeScript (Vue, Svelte), and code outside `allow.read`. A file the parser rejected (see `parse_error` below) hides what it imports, so its raw text is read for what it may name, without a parser and without pairing quotes or lines, and it is a possible importer of a project file, with reason `importer_unparsed`, when one of these holds. (1) The text spells every word of a name by which that file can be imported: its name without the extension and without the `.d` of a declaration file (`protocol.d.ts` is imported as `./protocol`, `./protocol.js`; `styles.d.css.ts` as `./styles.css`), with each `moduleSuffixes` entry of a readable `tsconfig.json` or `jsconfig.json` taken off its end (`Button.ios.ts` as `./Button`), or the name of its directory for an `index` (also without such a suffix); a name of punctuation only is spelled by every text. `moduleSuffixes` are those of the config itself, else of the last of its relative `extends` (an array or a single path, `.json` may be left off) that sets any, as TypeScript lets an option of the child replace the inherited one; an extended file is an input of the graph like the config, read once however many ways lead to it, and a later visit that finds a file with another content than the one an earlier visit sealed (a directory put in the place of another) calls the graph stale. A `tsconfig.json`, `jsconfig.json` or extended file that is looked for and not found is taken as never there only if its directory has not changed since the graph was built; otherwise the graph is stale. A `%XX` escape in a failed file is read as well as unread (`./hello%20world.mjs` names `hello world.mjs`). Words are compared after Unicode normalisation (NFC) and full case folding on both sides (`ß` is `ss`, a final `ς` is `σ`, `İ` is `i` and a combining dot, so a file system that ignores case or normalisation is covered) and have no length limit; a word is a run of letters, digits, `_` and `$`. A name split by tabs or line breaks, which a module specifier ignores (a URL drops them), or by a backslash that continues a line (before a line feed, a carriage return, U+2028 or U+2029), counts as one word; the joined text is built from the raw text first, and the raw and the joined text are each folded on their own, so `cafe`, a continuation and a combining accent spell `café`; the words of the joined text before folding are kept as well, so the same text still spells `cafe`. (2) The text has a quote or backtick after a path whose last segment is `.` or `..`, with or without any number of slashes (`'.'`, `'../'`, `` `.//` ``, `` `./kid/..` ``), which names a directory by no word; tabs, line breaks and continued lines inside it are ignored as in a name. (3) The text spells a package name of the project, or the project has a package name of punctuation only, or a manifest (`package.json`, `tsconfig.json`, `jsconfig.json`) that could not be read (a syntax error, over `budget.max_file_kb`, not readable by the caller; a tsconfig may have comments and trailing commas; a `tsconfig.json` or `jsconfig.json` that `extends` a package, a file that cannot be read or a chain that loops or is deeper than 16 counts as one that cannot be read): the file may import anything in it. A byte order mark at the start of a manifest is ignored. The words are those of the whole text, comments and strings included, so a failed file that merely mentions a name counts as importing it, which errs towards `uncertain`; nothing depends on how long a string is or where a line ends. Matching looks each name up through the failed file that spells its rarest word, so its cost does not grow with the product of files and failed files in practice; it still does when the failed files spell disjoint sets of common words (about 18,000 two-word names at 20,000 files took 1.4 s). A specifier of a parsed file that is a relative path, an absolute path inside the project or a `file:` URL is resolved to the files that Node (as CommonJS or as ESM) or TypeScript (any `moduleResolution`) could load for it by the rules listed here, which are not all of theirs (see the blind spots above), not to the one a tool would pick, because the scan does not know the mode, the `exports` of a package or the `paths` in use, and a wrong pick hides the real target. The candidates are the path as written and without a `?query` or `#fragment`, and percent-decoded (`./hello%20world.mjs`); each with the extensions Node and TypeScript add (`.ts`, `.tsx`, `.mts`, `.cts`, `.js`, `.jsx`, `.mjs`, `.cjs`, `.json`, `.d.ts`, `.d.mts`, `.d.cts`), a `.js`-style import as its TypeScript source and as its declaration file (`./protocol.js` as `protocol.d.ts`, `./x.mjs` as `x.d.mts`, `./x.cjs` as `x.d.cts`), `./styles.css` as `styles.d.css.ts` (with a suffix on either side of the `.d`), each `moduleSuffixes` entry of the project, in the case it is written in, before the extension, and no suffix; and, for a directory, its `index` in each of these forms. What a tool substitutes is more than can be listed without a gap (`./widget.jsx` for `widget.ios.d.ts`), so the candidates also hold every script of the directory the path points into that can be imported by the words of the last segment, less its extension and a `.d` (the words of a name are read by the rules below: its extension, a `.d` and a `moduleSuffixes` entry taken off), so `./fr-CA.js` is not `fr.ts`; a last segment with an extension that is not a script's (`./lib.json`, `./panel.generated`) has no such files; and, for a directory the path names, its `index` files by the same rule. The file system's case does not matter to that rule. Exactly one candidate that exists is the target, as before: its exports that the import names are `used`. More than one is the use of none of them: each is `uncertain` with reason `ambiguous_import` unless a statement or an edge shows a use of it. So is a single candidate in a directory with a `package.json`, whose `main`, `types` or `exports` are not read. A specifier with no candidate that exists is never dropped: every project file whose name it spells by the words above is `uncertain` with reason `unresolved_import`, unless a statement or an edge shows a use. `import('./x').T` in a type, and `import('./x')` in a block comment (`@type {import('./x').T}` of a JavaScript file), is a use of the module (`namespace_import`). A file that is a possible importer leaves the exports of what it may import that nothing positively uses `uncertain`; an export that a parsed statement or an edge of the graph shows to be used stays `used`. A failed file that spells no name of a project file, has no such path and is recorded by the graph as importing nothing makes no export uncertain. A name spelled with an escape other than a continued line (`\u0061`) is not read. The model is told to confirm with a text search (`exec` of `grep` or `rg` when `allow.exec` has one, else `fs.read`) before it deletes anything. A language server is the way to a proof, and a later backend of the same three functions.

Two cheap checks make the verdict less wrong; they are evidence too, and are not to grow into a proof. The sources are read by a real parser (`oxc_parser`, with `oxc_semantic` for what a name is bound to) on top of a lossy graph, so what the file says is read from its syntax tree and not guessed from the look of a line; the checks still cannot promise that a mistake of the graph, or a use the sources do not show, is always caught. Where it can tell that it does not know, it says so and does not answer `unreferenced`: a file that does not parse, or nests so deeply that the parser cannot read it (more than 512 open brackets in the bytes, or a file that kills the parser: see below), is `uncertain` as a whole with reason `parse_error`, and a file with something in its exports that the tree shows but that cannot be put down as a name (a computed key in an exported pattern, an export clause that names nothing the file declares or imports) is `uncertain` with reason `unparsed_exports`; both are said under `uncertain` for the file even when every export that is known is used, and `code.references` leaves `exported` out for such a file.

Beyond that, an export is `unreferenced` only when `coverage.complete` is true (otherwise `uncertain`, reason `coverage_incomplete`; script files of the graph that the caller may not read count against it too, wherever the files are), and only when its name is spelled in no readable script file that may reach its file, and in its own file only at its declaration or in an export clause (otherwise `uncertain`, reason `name_mentioned`, `at` the first mention); for a default export also when no other file imports its file by a graph edge or a specifier that could be it.

A file may reach another when it is an importer of it or of a barrel of it, has a statement naming a package, alias or path the scan cannot place, or spells the words of its name; a spelling that its file binds itself (a declaration, or an import from another module) does not count. Words are found in the raw text, independently of the parse, so a parse that fails or is wrong does not hide them.

The parser runs in a process of its own (the ader binary started again as `__code-parse`, with an empty environment, only its two pipes and a stack of 256 MiB), because nothing limits how deep a file may nest and a file too deep for the stack ends the process that parses it.

A worker that dies on a file makes that file a `parse_error` and a new worker reads the rest; a call fails with `parser_failed` when workers die on three files in a row, and with `parser_unavailable` when none can be started. The worker lives for the call and is killed and reaped when the call ends, at the deadline and on cancellation, so a single long parse is interrupted too.

The worker takes no step against a descriptor that ader was started with and did not mark close-on-exec: it would be inherited, because closing it is not possible with ader's current safe-Rust APIs. A launcher should close such descriptors or set close-on-exec on them; ader opens none itself.

An answer is taken up to 32 times the text plus 1 MiB and never beyond 256 MiB, whatever `budget.max_file_kb` allows. The ceiling is reached at a source of about 8 MB (8,355,840 bytes), and a larger source gets no larger answer. The worker measures its own answer: for a file whose answer would be longer it says that the file cannot be read, so the file is a typed `parse_error` (a result of the file, which no crash count or memory sees) and counts as a failed importer (`importer_unparsed`, above).

Every request carries a number and the hash of its text, and an answer that does not say both (a reply sent twice, a late one) is a protocol error: the worker is killed and the file is a `parse_error`, as it is for an answer that is not JSON or that claims more than it may (a worker that works never does). That result stays with the call that got it: no source cache, index or crash memory outside the call holds it, and an index built from it is not kept, so the next call reads the file again. Requests and answers cross on separate threads, so a worker that writes a long answer while ader writes a long request does not stop either.

A file is remembered as one that kills the parser only when the worker was seen to die by a signal or a non-zero exit with the request written whole; an answer cut short from a live worker, a pipe that broke before the request was sent, a clean exit and an ambiguous death say nothing of the file and are not kept (the call that got one uses it, and the next reads the file again). A remembered file stays so until it changes, up to 4,096 files (past that the memory is cleared), the third of a run of failures included; a file that several calls meet at once is read once, and only the call that reads it counts the failure.

A killed worker takes its process group with it; the killed processes are left to the system's reaper (the worker itself is reaped), and a descendant that leaves the group keeps running with its ends of the pipes, but ader's reader and writer threads and descriptors for them are released within a tick (50 ms) of the kill, since the pipes are polled and never waited on. The check runs under the script's deadline: a call that cannot finish it throws instead of answering.

Symbols are always `file:name` (`src/gen/m007.ts:parseRow`), never a bare name: the graph has
several nodes for many names (112 of 257 in the T9 measurement). A bare or unknown name throws
`CodeError` with `code: "bad_symbol"` / `"unknown_symbol"` (a name declared in several files is
`"ambiguous_symbol"`) and a hint that lists the `file:name` addresses of that name. One call returns the
whole list; if the final, redacted result would not fit in `hooks.truncate_kb` the call throws a
`Violation` (rule `hooks.truncate_kb`) whose hint says how to ask for less (`code.exports`: pass `file`).
A code result is never cut. The graph and every source file it reads count against `budget.max_file_kb` like
`fs.read`; over it the call throws the same `budget.max_file_kb` `Violation`.

**The graph** is the `graph.json` that `draht-tools kg build` writes, by default
`.planning/codebase/graph.json`; `[code] graph = "path"` in `ader.toml` names another
(project-relative, inside `allow.read`; `code.*` is not registered when it is not; in a global and a project `ader.toml` the project's value wins, see
`docs/config.md`). Only files under `allow.read` exist for `code.*`: the graph is cut down to them as it is
read, so no result, hint or error names another path and a symbol of such a file is `unknown_symbol`. ader only reads it, it never runs `draht-tools`: build
it before the task, or from a script with `exec` if `draht-tools` is in `allow.exec`.
`code.*` is registered when that file exists. **Staleness:** every call compares the graph's
modification time with every file it describes, the project's indexed source files (TS/JS, Go, Rust,
Python) and the files that decide how modules resolve and which files count (`package.json`, `tsconfig.json`, `jsconfig.json`, `.gitignore`, `.ignore`), found by the rules of `draht-tools kg build`: in a git checkout (a `.git` in the root) the files git does not
ignore, hidden directories and `dist` included, `.ignore` files not honoured; elsewhere every directory except hidden
ones and `node_modules`, `dist`, `build`, `out`, `target`, `vendor`, `tmp` and the like, no ignore file honoured. A changed or
missing file, a new one, or a readable indexed file that is not in the graph although it is older than it (a copy or a move; a file kg is known to leave out is `unindexed_files` instead), throws `CodeError` with `code: "graph_stale"` that names the files. A graph that cannot be read
or is not whole (malformed, an edge to a node that is not there, a node without an id) is `graph_invalid`, none at all `graph_missing`.
**The configs rule.** Whether the files that decide how names resolve are as the graph saw them is judged afresh on every call, from the file system alone: nothing about them is kept between calls or in `.ader`. Let B be the graph file's modification time, which `draht-tools kg build` sets when it is done (the graph holds no earlier time, so a change made while the build runs is not told from one made just after it: a known limit). Every `tsconfig.json`, `jsconfig.json`, `package.json`, `.gitignore` and `.ignore` of the walk, and every config that an `extends` leads to (all of them, by a walk of the chains that has no depth limit and fails the call as `config_chain_too_large` past 4,096 files), must have a change time (ctime) not after B, and so must every directory from the project root down to it; for a config that is not there, the nearest directory that is, and those above it, so a deleted, renamed, replaced or re-created config, a swapped directory, and a file put back with its old time are all caught, because a program cannot set a ctime. The directories that hold the graph's files and those the walk goes through are held to the same rule, which is what catches a source directory swapped for another with the same sizes and times. The rule over-approximates on purpose: any other change to one of those directories (a file added, a rename) is stale too, and so is the first call after `.ader` is made in the project root when the graph is older than it, so a project of ader should have `.ader` before it builds its graph; one `draht-tools kg build` after that settles it (a rebuild is the cure, so the cost of a false alarm is one build; `.ader` itself and the directory of the graph are not held to the rule). A source file whose own inode changed after the graph although its mtime did not (a copy that kept its time, a `chmod`) is compared by a hash of its content with what an earlier visit saw (`.ader/code-seen.json`, written by ader, not by the project, and only when `.ader` is already there): the same content is not stale, other content is; a file no earlier visit saw cannot be compared, so it is stale, and the hint says to rebuild and, when `draht-tools kg build` leaves an unchanged graph file untouched, to `touch` it. A package name that the graph links to a file, and that no manifest or config here answers to now, is stale too (a manifest was deleted): this is judged for the import statement at the line the graph's edge has, and only when that line has one statement, because the graph says which line made an edge, not which statement on it did: a line with two imports, one of them of such a package, is stale. The cache is read and written only in a real `.ader` directory (a link in its place, or at the name of the file or of its temporary, is not followed), and a manifest that the read policy denies now is never named; it counts as unreadable files. A graph whose nodes or edges do not hold together is `graph_invalid`: that includes an edge between the wrong kinds of node and a definition without a source file. Its message never carries a node id or a path.

**What the graph lacks, and what ader does about it**

| Gap in `graph.json` | Handling |
| --- | --- |
| No "exported" attribute | Read for TS/JS in the adapter from the syntax tree of the source: every declarator and the names of a destructuring pattern of any depth, `export { a as b }`, every form of `export default`, `export declare`, namespaces, enums and overloads. Other languages and CommonJS files are not derived: listed under `skipped` (counts and examples), or `CodeError` `unsupported` when `file` names one. |
| Re-exports are file-to-file edges, one per pair of files | Read from the sources: every `export ... from` statement of every barrel is read, so named and aliased re-exports count as use and are followed through chains and cycles of barrels in `code.references`. `export *` passes named exports only, never the default export and never a private declaration. |
| A default import has no symbol edge, and named imports are missed in some spellings | Read from the sources: the `import` statements are read from the importing files, each statement on its own line, and a specifier is resolved to one file in the order of Node and TypeScript (the exact path, then extensions, then `index`; a `.js` import also means its `.ts`), never by stripping extensions. Several candidates, or a directory with a manifest, are `uncertain`. |
| Dynamic imports, `import * as`, `import x, * as`, `require` are file-to-file edges | Reported, not guessed: the exports of such a file (or of one a barrel re-exports) that nothing else references are `uncertain`, not `unreferenced`, and the importer is named in `uncertain` with `dynamic_import`, `namespace_import`, `unresolved_import` (the graph links the files but the importer only names a package or an alias, so the statement cannot be tied to the file; or a path of a parsed file names no file but spells this one's name) or `ambiguous_import` (a path of a parsed file may be this file or another) or `importer_unparsed` (the graph links the files and the importer could not be read, whatever the cause: a syntax error, nesting beyond what is read, a parser that died; it may use any export. Every reason that holds is reported: a failed importer that the graph records as dynamic says `dynamic_import` and `importer_unparsed`). |
| Repeated calls are one edge per calling function | Reported: `code.references` says `incomplete: ["repeated_calls"]` when it lists a call. |
| Name lookup picks one node silently (112 of 257 names have several) | Addresses are `file:name`. A name declared twice in one TS/JS file (overloads, merged declarations) is one symbol; elsewhere it is `ambiguous_symbol`. |

Limits: a `require` or `import()` with an argument that is not a string literal is not seen. A file is CommonJS, and `skipped`, when `export =` is there or when `module` or `exports` is used and no declaration of the file binds it (`module.exports`, `exports.x`, `Object.assign(exports, ...)`, `const m = module`, `require.main === module`, `typeof module`): that is decided by scope, so a parameter named `module` is not one, and ESM syntax beside such a use does not make the file a module. CommonJS files say nothing about `exported`. Destructured bindings are listed at any depth, under the name they bind. An `export default` of an expression is listed as `default`; of a name, as that declaration. A force-added file that git ignores is not noticed as new. The graph's own limits apply too (no
tsconfig path aliases; a method is not an export). A declaration kg leaves out (the later ones on a line, the later bindings of `export const a = 1, b = 2`) is read from the source and listed. `code.exports` and `code.references` read every script file
of the graph once (cached per graph), so one source over `budget.max_file_kb` makes them throw the budget
`Violation`. The rule for `unreferenced` is the one that reproduces T9 36/36: no
`imports`, `calls`, `instantiates`, `inherits`/`extends`/`implements` edge from another file and no
re-export of it.

Errors are `CodeError` with `code` and `hint` (`graph_missing`, `graph_stale`, `graph_invalid`,
`unknown_file`, `unknown_symbol`, `bad_symbol`, `ambiguous_symbol`, `unsupported`, `source_unreadable`, `parser_failed`, `parser_unavailable`);
`api("code")` shows the same list to the model only when the graph exists. The calls go through the
same hook pipeline as `fs.*` (audit log, redaction, deadline) and read files only inside `allow.read`.

A later backend (a language server) answers the same three functions.
## Develop

```sh
nix develop        # or: direnv allow
cargo test
cargo run
```

## Evals

[`evals/spike0`](evals/spike0) holds the Spike 0 kit: 11 small coding tasks with
objective checks (T9–T11 are the harder ones), run against draht with its 4 standard tools,
with codemode only, and with codemode plus a prompt hint. It becomes ader's eval suite later.
The live A/B for the code graph (T9 with and without `tools.code.*`, 3 runs per mode, tokens, turns and voluntary use):
`evals/spike0/ab-code.sh anthropic/claude-haiku-5-5:low 3` (needs `ANTHROPIC_API_KEY`, the release binary and `draht-tools`).
Results: [draht-dev/ops#198](https://github.com/draht-dev/ops/issues/198); raw data on the
branch of [draht-dev/ader#20](https://github.com/draht-dev/ader/pull/20).

## License

MIT
