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
| `anthropic/claude-haiku-5-5` | `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN` | `ANTHROPIC_BASE_URL` (https://api.anthropic.com) |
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

Every event of a response is booked before it is judged: text, reasoning (`reasoning`, `reasoning_content`, `reasoning_details`), a tool fragment, a `finish_reason` or a legacy `function_call` all count as output, so an error in the same event, or a disconnect after any of them, is one unknown bill and is not retried. Usage keeps the larger figure of repeated chunks (an interim 120 then a total of 180 counts 180), and `budget.tokens` counts the larger of the total and the sum of its known parts. An error body that was cut at ader's 64 KiB read limit, or could not be read to its end, shows only the status; it is an unknown bill too (the call may have been billed), and is not retried. An Anthropic `usage: {}` falls back to the usage nested in the error, like `null`. Uploading a request has a deadline of about 120 s, so a cancelled or stalled request cannot keep a worker blocked.
Malformed means unknown bill. Every event and every complete HTTP error body is read strictly: a member given twice in one object, bytes that are not UTF-8, a number or nesting `serde_json` cannot hold, a field of the wrong type (`content: 5`, `index: "0"`, an `id` that is not a string, `tool_calls` that is not an array, a `function` that is not an object), a stream that ends inside an event, and a usage that is not valid (a count that is not a whole number, a `cost` that is not a cost, two spellings of one count that disagree: `prompt_cache_hit_tokens` against `prompt_tokens_details.cached_tokens`, `cache_write` against `cache_write_tokens`; a details object that is not an object) make the turn fail and its bill unknown, like a cut-off error body: it is not retried, runs its tools never, and a run with a token budget stops. A lower number that happens to be readable is never booked in its place; the per-field maximum applies only to well-formed counts. Groq's `x_groq.usage` counts like `usage`. A turn runs all its tools or none: every call's arguments are parsed strictly (one object, no member given twice), and when any call fails that, no call of the turn runs and each gets an error result ("not run: a call in this turn had invalid arguments"); a single well-formed call still runs. An id-only call is open (its payload is still to come), so a keyless fragment next to it cannot choose between calls. On the Anthropic stream, two `tool_use` blocks with one id, a block with an `input` at its start and `input_json_delta` as well, a `tool_use` after the stop reason, a second stop reason that differs and an `input` that is not one strict JSON object (the others of the turn then do not run either) fail the turn, a `tool_use` whose id is not a string, an `input` that is not an object, a `partial_json` that is not a string and a block index that is not valid or is used twice make the bill unknown, and the usage of every event (top level and in `message`, on `message_start`, `message_delta` and `message_stop`) counts in the per-field maximum. The message ends at `message_stop`: what follows is not read, so a server that holds the connection open does not hold the turn. **A bill is known only after a clean finish (Rule C).** Every event and every HTTP body is one JSON object read strictly: a byte order mark, bytes that are not UTF-8 on any line, an array or a scalar as the envelope, and a line cut off at the end of the body (a field name included) are malformed; so is an HTTP error body that is JSON and not one strict object. An error body is JSON if its Content-Type is `application/json` or `+json`, or, with no JSON type, if it starts (after an optional BOM) with `{` or `[`; JSON with a BOM, a member twice or an array, and text under a JSON type, make the bill unknown (no retry). Any other body is text (a gateway's `text/html`): it carries no usage report, so it is a known zero, is quoted and capped and masked as before, and the call is retried as before. The stream must reach its terminal event and then end cleanly: `[DONE]`, or a `finish_reason` and the end of the body, or `message_stop` (Anthropic), or an `error` event that is the last event. An `error` event followed only by `[DONE]` and the end of the body is a clean end (OpenRouter sends it so): its usage is the bill and the retry is gated by it. Any other event after `[DONE]` or after an error event, a transport error, a disconnect or a Content-Length mismatch at any point, and usage places whose spellings of one count disagree (`prompt_cache_hit_tokens` against `prompt_tokens_details.cached_tokens`, `cache_write` against `cache_write_tokens`, even between the outer and the error usage or in an HTTP body) make the bill unknown. Where the reads are cut never matters: everything goes through one SSE parser and one terminal state, and a replay of each fixture at every byte cut must give the outcome of the whole stream. After `[DONE]` or a last error event (on Anthropic only an error event) the body is read on through that parser for at most 2 s or 64 KiB: an event in that time (comments and blank lines are nothing) makes the bill unknown, and a line cut in the middle does too;  no event is a clean end, so a server that holds the connection open does not hold the turn. A cancel in the middle of a stream is an unknown bill too: the usage that was still to come is not known. A conflict or an ambiguity is read to the terminal event first and then fails the turn with the merged bill; if the stream was not clean the bill is unknown. Once the answer began (HTTP 200) nothing received is no proof of a zero bill: a body that is no stream, a disconnect or a cancel after a role-only chunk or inside the first event is an unknown bill. Counts that contradict their totals (hit plus miss above `prompt_tokens`, a detail such as `reasoning_tokens` or `cached_tokens` above the total it belongs to) make the bill unknown, and `choices[].usage`, Anthropic's `message.usage` in an error body and `x_groq.usage` join the per-field maximum. An entry with an index or id is never dropped as empty (with no name it is an ambiguity), and a fragment with only `extra_content` goes to the single open call of an unindexed stream, or is an ambiguity. On Anthropic an `input_json_delta` that is blank is not `{}` (it fails the strict parse and stops the other calls), a delta, a block start or a block stop of a tool after the stop reason, a numeric tool name or stop reason, a text delta that is not a string, and a block stopped twice fail the turn, and a tool call in a turn that did not end in `tool_use` is refused; ader runs a turn's tools only after `tool_use` (or the plain `stop` of Chat Completions servers). A `tool_calls` entry whose `type` is not `function` is malformed, empty or blank arguments are not `{}` but fail the strict parse like any other arguments that are not one object, and a second payload for a call that is whole (`{}{}`) is such text too: every call of the turn gets an error result. Provider extras are kept and sent back byte for byte: DeepSeek's `reasoning_content` (an empty one too) and Gemini's `extra_content` (`google.thought_signature`, on the message and on each tool call); like a signed thinking block they cannot be masked, so a configured credential inside one stops the task before the request.
Round 15: the 64 KiB and the 2 s after `[DONE]` or a last error event are counted from the byte right after that event (what the parser already holds counts, and bytes beyond the bound are never looked at), so what is examined does not depend on where the reads were cut; a line is judged by its own size (over 16 MiB is an error, 16 MiB less one byte is not) as it is consumed, not by what a read brought. A stream that carries a second completion (another `id` on a later chunk, a second `message_start`) is malformed. On Anthropic, a delta with no type, a type that is no string, or one this client does not know is malformed while a tool block is open and for a tool block's index, and any delta for a closed tool block is; an unknown string type for another block stays skipped, a text block whose `text` is not a string is malformed, `cache_creation.ephemeral_5m_input_tokens` plus `ephemeral_1h_input_tokens` counts as cache writes (per-field maximum with the flat count), and `output_tokens_details.thinking_tokens` above `output_tokens` makes the bill unknown. On OpenAI-compatible servers the usage of `choices[]` counts in HTTP error bodies as in streams, contradictions (a part above its whole, hit plus miss above `prompt_tokens` with either spelling of the hits) are checked after a missing prompt or completion count was derived from `total_tokens`, and OpenRouter's `reasoning_details` merge as draht merges them (only consecutive deltas of one entry and index, in order, `text: null` never replaces text). A stream that reported no usage at all (`[DONE]` alone, a role-only chunk, `message_stop` alone) is an unknown bill, never a known zero; so is a cancel while an HTTP error body is being read. A turn also runs none of its calls when one of them fails the tool schema (`{}`, `{"code": 5}`) or names another tool: each gets an error result.
Round 16: every Anthropic event has a string `type` (one without is malformed; an unknown string type is skipped only while no tool block is open), `message_start` is the first event (an `error` may precede it) and carries no `stop_reason`. Cache writes by lifetime take the largest count of each lifetime over all events and places, sum them, and then take the larger of that and the flat `cache_creation_input_tokens`; `thinking_tokens` with no `output_tokens` is an unknown bill. Prices: 5-minute cache writes cost 1.25x and 1-hour writes 2x the input price (as draht's `calculateCost`), and a write count with no split by lifetime is priced at 2x, an upper bound that never undercounts. On OpenAI-compatible servers a completion `id` that is not a string is malformed; Azure's content-filter annotation chunks (empty `id`, no delta content) are metadata and exempt from the identity check, while a chunk with content and another id is still another completion; Together's `finish_reason: "eos"` ends the turn like `stop`; for an OpenRouter call with `is_byok: true` the cost is the fee plus `cost_details.upstream_inference_cost` (or the prompt and completion upstream costs when the total is null), and accounting that cannot be completed gives no cost, as in draht's `openrouter-cost.ts` (a server that names no `is_byok` charged its `cost`); the details of the prompt (cached, written, missed, audio tokens) and of the completion (reasoning, audio) are disjoint, so each side's sum stays within its own total and both together within `total_tokens`; a `reasoning.text` detail that has a signature and no text is stored with an empty text, as draht does. A tool call is checked against the schema it was advertised with (exactly the allowed properties, the required ones, their types): one that fails it stops every call of its turn.
Round 17: the details of a usage are not summed (text, audio and cached tokens of a prompt overlap, as LiteLLM and Azure report them): each is bounded by its own side, the largest detail of the prompt and the largest of the completion together by `total_tokens`, and DeepSeek's hit and miss counts by `prompt_tokens`; every count in a details object is a whole number, audio included. The completion id is kept from the first chunk that carries content, an empty one included, and only content-free chunks with an empty id (Azure's annotations) are exempt. OpenRouter's BYOK accounting is completed across chunks and places: the upstream charge is the larger of `upstream_inference_cost` and the sum of the prompt and completion upstream costs. On Anthropic, an `event:` line that differs from the JSON `type` is malformed; after `message_stop` the body is read on for at most 2 s or 64 KiB like after `[DONE]` (an event, a cut line, a disconnect or a Content-Length mismatch is an unknown bill, silence is clean); and `cost`, `is_byok` and `cost_details` in an Anthropic-compatible router's usage (OpenRouter's Messages endpoint) are booked as on the OpenAI provider, the reported cost winning over the table price.
Round 18: of a usage only the recognised counts are validated (prompt, completion and total tokens, the cache, audio, image, text, reasoning and prediction counts, the Anthropic counts), at any depth, each a whole number or null; an object in a count field is malformed and cannot hide behind a valid number of another chunk, and a field the provider does not read (Qwen's `"cache_type":"implicit"`) is ignored whatever its type. Only the groups documented as disjoint are summed: the prompt cache group (read, write, miss) within the prompt, accepted and rejected predictions within the completion, each detail within its own side, and across the sides the larger of the largest detail and the group of each side within `total_tokens`; modalities are never summed. A BYOK call is known only when `upstream_inference_cost` is positive or both its prompt and completions parts are given (the larger of total and parts counts); otherwise its bill is unknown and no table price stands in for it. A cost a response reports never lowers the bill below the table price: where the model has one, the larger of the two is booked, on both providers. Anthropic: `usage.iterations[]` are summed field by field and the larger of that and the top level counts (a compaction call books all its iterations); a `message_start` with content is malformed. OpenRouter's `deferred_tools_details.total_tokens` is a floor for the total. A bare `data` line is an empty data field, so after the terminal event it is an event. A credential in opaque content (thinking, reasoning, extra content) stops the task when the response arrives, before any tool of that turn runs and before a final answer is returned.
Round 19: OpenRouter's `deferred_tools_details.total_tokens` is a floor for the total on the Anthropic Messages endpoint too (Billing and Response carry it). vLLM's `delta.reasoning` is assembled and replayed as `reasoning`, apart from `reasoning_content` (OpenRouter's `reasoning` summary is not replayed beside its `reasoning_details`); `reasoning` and `compaction` blocks are opaque content for the credential scan on arrival. A `compaction` block takes its `content` and `encrypted_content` from `compaction_delta` and is replayed as received; `citations_delta` is kept in the text block's `citations`; any other unknown delta that carries fields fails the turn (one with nothing but its type is still ignored). The kit reads draht's provisional `pending` snapshot (no response id yet) as taking the id of the completed message that follows.
Round 20: a gateway's `reasoning_delta` on a thinking block (cc-max-proxy) is thinking text, appended like `thinking_delta`. OpenAI-compatible `reasoning` is always assembled, so the credential scan on arrival reads it even when it is not replayed beside `reasoning_details`. Known limit: a stream with server-tool blocks (`server_tool_use` with `input_json_delta`: web search, code execution) fails the turn with an unknown bill; ader never requests server tools.


A `thinking` or `redacted_thinking` block is replayed with every field value (the thinking text, the signature, the data) identical to what was received, because the provider's signature covers it (the JSON key order of the block may differ) and a masked block would fail the next request. If a configured credential is inside one, the task stops before the request (it can be sent neither unchanged nor masked).

A turn whose `finish_reason` is `error`, `function_call` (the deprecated shape), unknown (with tool calls) or changes later (`length` then `stop`) never runs
its tool calls. Tool calls are put together only when the stream has ended (`crates/llm/src/assemble.rs` holds the rules); every fragment is recorded as received and its argument text, whitespace included, is appended verbatim. If any fragment has an `index`, all must, and the index is the key (one id and one name per index, an id on one index only). Without indexes an id opens or continues that id's call, and a fragment with no key continues the one open call (or, with a name, starts one when none is open); a later fragment never binds a key to an earlier one. A call's arguments must be exactly one JSON value, scalars included (`true {...}` is two values). Anything else (conflicting ids, indexes or names; a mix of indexed and unindexed fragments; a keyless fragment with none or several calls open; a second value; a tool-call fragment after the `finish_reason`; two entries for the one choice in one chunk; a call that never got a name) makes the whole turn a stream error, with no tool run and the usage still read and billed. Arguments that are malformed inside an unambiguous call (not JSON, or not an object) are not a whole-turn rejection: that one call fails and the model gets the error to answer. A turn that ends in `stop` with complete tool calls does run them, deliberately: Ollama-style servers end their tool turns with `stop`, and the calls were received whole (`length` and `content_filter` never do); `delta.refusal` is a refusal. OpenRouter's `reasoning_details` are kept in order and replayed on the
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

With a graph from `draht-tools kg build`, scripts can ask which exports are used (`code.exports`), where a symbol is
used (`code.references`) and which files import a file (`code.importers`). Without a graph the functions do not exist.
What an answer means and what it cannot see: [docs/code.md](docs/code.md).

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
