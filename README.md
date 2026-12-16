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

## Providers

The provider is the first part of `model.use` in `ader.toml` or of `--model`; Anthropic stays the default.
Keys and base URLs come **from the environment only**, never from `ader.toml` (a project file must not be
able to send a key to a host of its choosing; `[model] base_url` is not a setting).

| `--model` | key | base URL (default) |
|---|---|---|
| `anthropic/claude-haiku-5-5` | `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN` | `ANTHROPIC_BASE_URL` (api.anthropic.com) |
| `openai/<model>` | `OPENAI_API_KEY` (optional when `OPENAI_BASE_URL` is set) | `OPENAI_BASE_URL` (https://api.openai.com/v1) |
| `openrouter/<vendor>/<model>` | `OPENROUTER_API_KEY` | `OPENROUTER_BASE_URL` (https://openrouter.ai/api/v1) |
| `openai-compat/<model>` | `OPENAI_COMPAT_API_KEY` (optional) | `OPENAI_COMPAT_BASE_URL` (required: llama.cpp, vLLM, Ollama `/v1`) |

`openai-compat` has its own variables so that a local server never receives `OPENAI_API_KEY`.
The last three speak Chat Completions with streaming, `stream_options.include_usage` and one function tool `codemode`.
`--effort` becomes `reasoning_effort` (OpenAI; `xhigh` and `max` are sent as `high`) or `reasoning.effort` (OpenRouter;
`max` is sent as `xhigh`); `openai-compat` sends none.

Caching: ader sends no cache breakpoints to these providers and pads nothing. The prefix (tool, system message, history)
is byte-stable and append-only, and the server caches it by itself. Usage is split into uncached input, cache read,
cache write and output without counting a token twice (`prompt_tokens` includes `cached_tokens`, and OpenRouter's
`cache_write_tokens`). What a provider does not report is unknown: `null` in the session log, `?` in the summary line,
never 0. OpenAI reports no cache writes. Cost is taken from ader's price table where it knows the model (a few OpenAI
models, only at api.openai.com), else from the cost the provider reports (OpenRouter `usage.cost`), else it is unknown.

Credentials: one rule. Every configured provider credential (the values of `ANTHROPIC_API_KEY`,
`ANTHROPIC_AUTH_TOKEN`, `OPENAI_API_KEY`, `OPENROUTER_API_KEY` and `OPENAI_COMPAT_API_KEY`, all of them, not only the
active provider's; as set and whitespace-trimmed) is replaced by `[redacted]` in everything ader writes or sends: the
request bodies to the provider (the task text and the replayed script), tool results, the session log, the audit log,
the json and rpc events (`text_delta`, `final_answer`, `script_start`/`script_end`, errors), stdout and stderr. A key
that streams in pieces is masked too: ader holds back the last bytes of the streamed text until it is clear they do
not start a key, and flushes them at the end. Provider error texts have every held and environment value of a credential or secret-looking variable (the active key, the others, values a handover supersedes) removed in one pass before they are cut, overlaps merged,
and a base URL with userinfo, a query or a fragment is refused (and never quoted). Masking applies to every string of a record,
object keys included (a credential used as a tool-input property name is masked), and to numbers that spell a secret.
One rule covers provider credentials and secret-looking environment variables (`*KEY*`, `*TOKEN*`, ...): a value is
masked only if it is at least 16 bytes (shorter heuristic secrets are not masked, by design) and is not one of ader's
protocol words (a fixed list of identifiers of 16 bytes or more, dotted or hyphenated ones included, such as
`reasoning_details`, `redacted_thinking`, `reasoning.encrypted` or `invalid_request_error`, kept in `ader-credentials`; a test fails if a longer identifier in the sources is missing from
it). A provider credential that is a protocol word, or a part of one (any substring, `reasoning_detail` for instance), is refused at start, and a heuristic secret that is one is not masked (a protocol word inside a longer credential is no such case: that credential is masked whole), so
provider replay, tool-call pairing and RPC error codes keep their names. Masking happens once, where text leaves the process: the cli writes
stdout and stderr only through one sink (a test reads the sources for a write that bypasses it), the agent masks the
whole outbound request (model, system prompt, tool declarations and every message, so a credential in a model id or an allowed path reaches no request or mock log) (so a tool-call id is masked the same way in the call and in its result), the session and audit
logs mask on write, and so do the spill files of long `tools.exec` and script output (streamed, so a secret split across two chunks is masked). Credentials that overlap or touch are one `[redacted]`. A key must be at least 16 bytes: any
configured credential variable shorter than that, of any provider, active or not, is refused at start with the variable's
name (for a keyless local server leave it unset; unset the variable of a provider you do not use), because it would mask
ordinary text or even a word of ader's own records. The public constructors of the providers refuse a short key too.
A launcher can hand the credentials over without putting them into ader's environment: with `ADER_CREDENTIALS_FD=<n>`
ader reads NUL-terminated `NAME=value` entries from that inherited descriptor (the evals kit does). The descriptor must
be an anonymous pipe (`/proc/self/fd/N` reads `pipe:[...]`) and is read to EOF: a regular file or memfd (which a child could open again and read), a socket, a tty and a named FIFO (reopening one waits for a writer) are refused. The handover is
one validated map: an entry that is cut off, not `NAME=value`, repeated, outside the allowlist (the five credential
variables, the four `*_BASE_URL` and the proxy variables) or not UTF-8 ends the run with exit 1 before anything is sent
(the kit's shell parsers exit 125); an empty pipe means no credentials. The same map feeds the masking list and the
provider lookup. When the handover is refused, an argument error does not quote the command line (the redactor does not know the credentials the handover carried). `--help` and `--version` do not read the handover at all (they never wait for the launcher to close the pipe): the startup rule covers the commands that run a task. ader makes itself non-dumpable as the
first thing it does, before it reads any argument. Limit: safe Rust cannot close a descriptor by number, so the drained
pipe stays open in ader and is inherited by what ader starts (it holds nothing once drained; `tools.exec` children get no
credential in their environment either, and not `ADER_CREDENTIALS_FD`). Documented limits: the output of the panic hook
and the stderr of the sandbox helper are not run through the masking sink. Programs started by `tools.exec` do not inherit any `*KEY*`/`*TOKEN*`/`*SECRET*`/
`*PASSWORD*` variable, nor `ANTHROPIC_*`, `OPENAI_*`, `OPENROUTER_*` or the proxy variables (`ALL_PROXY`,
`HTTP_PROXY`, `HTTPS_PROXY`, `NO_PROXY`, either case). `OpenAi`'s `Debug` omits the key.

Accounting is per call: every provider call (each response, and each failed or cut-off call that reported usage) gets
its own record in the session log (`assistant` or `failed_call`, with usage, `cost_usd` and `billed_tokens`). The task
cost is the sum of the calls' own costs (price tiers apply per call), and is null only if a billed call's cost is
unknown (`cost_unknown_calls` in the summary says how many). A price from the table needs the input and output counts, else the cost is null
unless the provider reported one itself. An absent cache field means, by Anthropic's convention, that no cache tokens were billed for that call, so it is priced as 0 cache tokens; the count itself stays null in the session log and shows as `?` in ader's own summary (the eval kit's tables show `-`). For an OpenAI-compatible server that omits `cached_tokens`, the whole prompt is priced as uncached input, an upper bound that is safe for budgets. A provider whose price cannot be bounded without a count (`Provider::price_inputs`) keeps the cost null without it. Token budget: a provider that sends only `total_tokens`
is counted by it; a call with no usable count at all **fails closed**, and so does a call that an earlier, retried attempt without one preceded: ader stops before running anything more
(exit 3, `budget_exceeded`, "token usage is unknown"), because `budget.tokens` could not be enforced. The measurements
stay null. A final answer without usage is still delivered.

A turn whose `finish_reason` is `error`, `function_call` (the deprecated shape), unknown (with tool calls) or changes later (`length` then `stop`) never runs
its tool calls; two calls with the same id, or one index given two ids, end the turn with an error. A turn that ends in `stop` with complete tool calls does run them, deliberately: Ollama-style servers end their tool turns with `stop`, and the calls were received whole (`length` and `content_filter` never do); `delta.refusal` is a refusal. OpenRouter's `reasoning_details` are kept in order and replayed on the
assistant message. For api.openai.com the completion limit is capped per model (gpt-4o: 16384) and `reasoning_effort`
is sent only to o-series and gpt-5 models.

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
