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
Results: [draht-dev/ops#198](https://github.com/draht-dev/ops/issues/198); raw data on the
branch of [draht-dev/ader#20](https://github.com/draht-dev/ader/pull/20).

## License

MIT
