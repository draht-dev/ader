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
deadline passes or the task is cancelled. Numbers that spell a registered secret, in either the
JSON or the JavaScript rendering, are redacted in results, in the audit log and in the generated
`omitted_bytes`.

## Code graph (`tools.code.*`)

When the project has a code graph, scripts get three functions for questions that otherwise cost
a grep loop. Without a graph the namespace does not exist and the prompt prefix is byte-identical
to a build without the feature (tested).

| Call | Returns |
| --- | --- |
| `code.exports({ unused?, file? })` | `{ exports: [{ symbol, kind, line, status }], uncertain, skipped }`. `status` is `used`, `unused` or `uncertain`; `unused: true` keeps `unused`, `false` keeps `used`. `file` is one file or a directory. |
| `code.references({ symbol })` | every import, call, instantiation, subclass and re-export of one symbol (barrels followed), plus `uncertain` importers |
| `code.importers({ file })` | the files that import, re-export or `import()` one file |

Symbols are always `file:name` (`src/gen/m007.ts:parseRow`), never a bare name: the graph has
several nodes for many names (112 of 257 in the T9 measurement). A bare or unknown name throws
`CodeError` with `code: "bad_symbol"` / `"unknown_symbol"` and a hint that lists the
`file:name` addresses of that name. One call returns the whole list; if it would not fit in
`hooks.truncate_kb` the call throws a `Violation` (rule `hooks.truncate_kb`) and says to pass
`file`. A code result is never cut.

**The graph** is the `graph.json` that `draht-tools kg build` writes, by default
`.planning/codebase/graph.json`; `[code] graph = "path"` in `ader.toml` names another
(project-relative, inside `allow.read`). ader only reads it, it never runs `draht-tools`: build
it before the task, or from a script with `exec` if `draht-tools` is in `allow.exec`.
`code.*` is registered when that file exists. **Staleness:** every call compares the graph's
modification time with every file it describes and with the project's indexed source files (TS/JS, Go, Rust,
Python, honouring `.gitignore`); a changed or missing file, or a new one, throws `CodeError` with `code: "graph_stale"`
that names the files. An unreadable or malformed graph is `graph_invalid`, none at all `graph_missing`.
(mtime, not a hash: a rebuild is the cure, so the cost of a false alarm is one build.)

**What the graph lacks, and what ader does about it**

| Gap in `graph.json` | Handling |
| --- | --- |
| No "exported" attribute | Closed for TS/JS in the adapter: read from the source (`export` at the start of the declaration line, `export { a as b }`, `export default name`). Other languages and CommonJS files are not derived: listed under `skipped` (counts and examples), or `CodeError` `unsupported` when `file` names one. |
| Re-exports are file-to-file edges | Closed: the `export ... from` statement is read from the barrel, so named, aliased and `export *` re-exports count as use and are followed through chains of barrels in `code.references`. A statement the scan cannot read counts as re-exporting everything. |
| Dynamic imports, `import * as`, `require` are file-to-file edges | Reported, not guessed: the exports of such a file that nothing else references are `uncertain`, not `unused`, and the file is named in `uncertain` with `dynamic_import` or `namespace_import`. |
| Name lookup picks one node silently (112 of 257 names have several) | Closed: addresses are `file:name`. A name declared twice in one TS/JS file (overloads, merged declarations) is one symbol; elsewhere it is `ambiguous_symbol`. |

Limits: exportedness comes from text, not a parser, so a block comment with a line that starts
with `export` is read as code. The graph's own limits apply too (no tsconfig path aliases;
a method is not an export). The rule for `unused` is the one that reproduces T9 36/36: no
`imports`, `calls`, `instantiates`, `inherits`/`extends`/`implements` edge from another file and no
re-export of it.

Errors are `CodeError` with `code` and `hint` (`graph_missing`, `graph_stale`, `graph_invalid`,
`unknown_file`, `unknown_symbol`, `bad_symbol`, `ambiguous_symbol`, `unsupported`, `source_unreadable`);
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
