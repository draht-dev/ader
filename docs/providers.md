# Provider behavior

See [models and environment variables](../README.md#providers) for setup,
[configuration](reference.md) for request defaults and [events](events.md)
for the output format. This guide describes what ader sends, accepts and
counts. The price tables describe the estimates in this checkout.

[Claude models](#claude-models) · [Proxies](#proxies) · [Request mapping](#request-mapping) ·
[Caching](#prompt-caching) · [Token counts](#token-counts) · [Cost](#cost-in-usd) ·
[Failures and retries](#streams-failures-and-retries) ·
[Tool calls](#when-tools-run) · [Replay](#replay-and-opaque-content)

## Claude models

Use the ID after `anthropic/`, for example `--model anthropic/claude-opus-5-6`.
Prices are in US dollars per million tokens, as of December 2026.

| Model | Input | Output | Cache read | Notes |
| --- | --- | --- | --- | --- |
| `claude-haiku-5-5` | 0.10 | 0.50 | 0.01 | The default. With a prompt over 100,000 tokens everything costs five times as much. |
| `claude-sonnet-5-6` | 2 | 10 | 0.10 | |
| `claude-opus-5-6` | 4 | 20 | 0.20 | Requires 30-day data retention. |
| `claude-fable-5-2` | 8 | 40 | 0.20 | Requires 30-day data retention. |

If your account has zero data retention, the API answers the last two with
HTTP 400 unless Anthropic has approved them for you. `claude-opus-5-5` works
there and costs the same as Opus 5.6.

These models think before they answer. Thinking is billed as output and counts
toward `model.max_tokens`. If an answer is cut off at that limit, raise it (up
to 128000) or use a lower `--effort`. Without `--effort` the API chooses
`medium`, for Fable 5.2 `high`.

## Proxies

Proxy settings also apply to **local model servers**. To reach a local server
directly, add its host to `NO_PROXY`. For example, `NO_PROXY=127.0.0.1,localhost`
excludes both spellings. Keep any other hosts you already exclude. Use a
comma-separated list. ader reads `no_proxy` only if `NO_PROXY` is unset.

For all providers, ader uses the first proxy URL it can parse. It checks these
variables in order.

1. `ALL_PROXY`, then `all_proxy`
2. `HTTPS_PROXY`, then `https_proxy`
3. `HTTP_PROXY`, then `http_proxy`

The order is the same for HTTP and HTTPS. Even `HTTPS_PROXY` can route a
request to an `http://` server. These variables apply to model requests.
[Network access for scripts and programs](network.md) has its own rules.

## Request mapping

The first component of `provider/id` selects the adapter. The rest becomes
`model`, including any further slashes. All requests are streamed POSTs.
Each advertises one tool, `codemode`, whose only argument is a string `code`.

| Adapter | Path appended to base URL | Output limit | Effort if set |
| --- | --- | --- | --- |
| `anthropic` | `/v1/messages` | `max_tokens` | `output_config.effort` |
| `openai` | `/chat/completions` | `max_completion_tokens`, capped at 16,384 for `gpt-4o*` and 32,768 for `gpt-4.1*` | `reasoning_effort` only for prefixes `o1`, `o3`, `o4`, `gpt-5`. Both `xhigh` and `max` become `high` |
| `openrouter` | `/chat/completions` | `max_tokens` | `reasoning.effort`, with `max` mapped to `xhigh` |
| `openai-compat` | `/chat/completions` | `max_tokens` | Omitted |

[Messages](https://github.com/draht-dev/ader/blob/main/crates/llm/src/anthropic.rs) uses `anthropic-version: 2026-10-21`
and `x-api-key` or bearer authentication. The tool has an `input_schema`.
Only the default Anthropic endpoint gets `eager_input_streaming: true`.
There is no explicit thinking, sampling or tool choice setting. Assistant
messages carry content blocks. Adjacent user text and tool results share a
user message. Each result references its `tool_use_id` and only failures set
`is_error`.

[Chat Completions](https://github.com/draht-dev/ader/blob/main/crates/llm/src/openai.rs) sends a bearer token when
configured, `stream_options.include_usage` and a function tool with
`parameters`. The two system blocks form one message separated by a blank
line. A textless assistant tool call has `content: null`. Each result gets
a separate `tool` message with the matching `tool_call_id`. Changing the
base URL preserves the adapter's request mapping.

Credential lookup prefers a handed-over value to the same environment
variable. Masking considers both, including trimmed forms. It covers the
outbound body, including model IDs, catalog text and tool-call IDs on
both sides of a call. Provider errors are masked before shortening.
Overlapping or adjacent matches become one redaction.
See [credential handling](security.md#credentials-and-redaction) for the
handover format and exceptions.

## Prompt caching

The [prefix](https://github.com/draht-dev/ader/blob/main/crates/core/src/prompt.rs) consists of the tool definition
(including the optional hint), the system instructions with the catalog's
TypeScript declarations, and the project's configuration section. Its
SHA-256 is logged as `prefix_hash`. It stays fixed for a task. New history
is appended at the end.

Messages places ephemeral cache breakpoints on both system blocks and on
the last user-side blocks at or before the current and previous request
boundaries. A pause can move a breakpoint back to the same block as another,
so there are at most four distinct breakpoints. `model.cache_ttl` sets the
lifetime of all of them: five minutes, or an hour (see [the prompt cache](cache.md#lifetime)).

Chat Completions sends no breakpoints or padding. It serializes `messages`
last so growing the array preserves the earlier bytes up to its closing
delimiter. Actual reuse depends on the server and model.

## Accounting

The [agent](https://github.com/draht-dev/ader/blob/main/crates/core/src/agent.rs) books each response and each billed
failed attempt, including retries, separately. In a session, look for
`assistant` and `failed_call` records. A counter omitted by any contributing
call is unknown in the total. JSON uses `null` for unknown and preserves an
explicit zero. The text summary shows unknown counts as `?`.
The cache hit rate is `cache_read / (input + cache_read +
cache_write)` when input and reads are known and the denominator is positive.
An absent write count contributes zero to that denominator.

### Token counts

Usage can arrive in pieces, including on an error or the final event. ader
merges valid reports by taking the largest non-null value for each field.
For example, interim and final reports of 120 and 180 output tokens count as
180. An empty usage object cannot hide another report.

| API | Usage locations | How the four counters are derived |
| --- | --- | --- |
| Messages | `usage`, `message.usage`, `error.usage` | `input_tokens`, `output_tokens`, `cache_read_input_tokens` and cache creation tokens |
| Chat Completions | `usage`, `error.usage`, `choices[].usage`, `x_groq.usage` | Subtract cache reads and writes from `prompt_tokens` for uncached input. `completion_tokens` usually includes reasoning. |

For Messages, take the largest reported count for each lifetime under
`cache_creation` (`ephemeral_5m_input_tokens` and `ephemeral_1h_input_tokens`).
Use the larger of their sum and `cache_creation_input_tokens`. For compaction,
sum `usage.iterations[]` field by field and compare those counts with the
outer counts using the same maximum rule. Cache writes are settled within each
iteration first, because one may report a single count and the next one
lifetimes.

For Chat Completions, a missing prompt or completion count can be derived
from `total_tokens` and the other count if the total covers it. Cache reads
come from `prompt_tokens_details.cached_tokens` or `prompt_cache_hit_tokens`.
Writes use `prompt_tokens_details.cache_write_tokens` or its `cache_write`
alias. Both APIs honor `deferred_tools_details.total_tokens` as a floor for
the total. Messages uses its own counts in place of a generic `total_tokens`.

The total can exceed the prompt and completion counts together. xAI reports
reasoning beside the completion. If prompt, completion and
`completion_tokens_details.reasoning_tokens` add up to the total exactly, output
is completion plus reasoning. For any other gap, as with Gemini, the output count
is unknown. Input and cache counts stay as reported, and the budget uses the total.

The [token budget](https://github.com/draht-dev/ader/blob/main/crates/llm/src/lib.rs) uses the larger of the reported
total and the sum of known parts. Without a total it needs both input and
output. After a successful response the agent checks the remaining budget,
including any earlier billed attempts. If usage is unknown or the budget
is exhausted, it stops before running tools or making another request
(exit 3). It can still deliver a complete final answer that needs no
further work. A missing dollar estimate alone does not stop a task.

### Invalid usage

A malformed report makes the bill unknown even when an earlier fragment
had plausible numbers. These checks cover nested reports and HTTP errors.

- Recognized counts must be unsigned integers or null. A details object
  must have the expected shape. Unused metadata such as `cache_type` is
  ignored. Two spellings of a count must agree, even across usage locations.
- A detail must fit its side when known. Messages thinking tokens require
  an output count and cannot exceed it. Check Chat Completions bounds after
  deriving any missing side.
- Cache hits, writes and misses form one disjoint prompt group. Accepted
  and rejected prediction tokens form one completion group. Check each group
  sum against its side. Text, audio, image and other modalities can overlap.
  For each side take the larger of its largest detail and its group sum.
  The two resulting bounds together must fit a reported total.
- Costs must be finite and nonnegative. A supplied `is_byok` must be a
  boolean or null. Incomplete accounting for a reported BYOK fee also
  makes the bill unknown.

### Cost in USD

ader prices each call before summing. When both a table estimate and a
reported charge exist, the larger wins. Either can stand alone. If any
billed call has neither, task `cost_usd` is null and `cost_unknown_calls`
counts the gaps.

The [Messages table](https://github.com/draht-dev/ader/blob/main/crates/llm/src/lib.rs) covers the exact
IDs of the [current Claude models](#claude-models) and of `claude-haiku-4-5`,
`claude-sonnet-5-5`, `claude-sonnet-5`, `claude-sonnet-4-6`, `claude-opus-5-5`,
`claude-opus-5`, `claude-opus-4-8`, `claude-opus-4-7`, `claude-opus-4-6`,
`claude-fable-5-1` and `claude-fable-5`, including on a custom endpoint.
The tier of Haiku 5.5 above 100,000 prompt tokens applies to the entire call.
Reads and writes count toward that threshold. Five-minute writes cost 1.25 times input, one-hour or unspecified writes twice input.
Omitted cache counters contribute zero to this estimate.

The [OpenAI table](https://github.com/draht-dev/ader/blob/main/crates/llm/src/openai.rs) applies only to the default
OpenAI endpoint and its listed aliases and snapshots of GPT-4o, 4o mini,
4.1, 4.1 mini and 4.1 nano. Cache writes cost the uncached input rate.
With no cache count the whole prompt is priced as uncached. Both tables
require input and output counts.

On either API, `usage.cost` is the charge unless `is_byok` is true. In that
case it is a fee. Add the larger available upstream amount from `cost_details`.

- a positive `upstream_inference_cost`
- `upstream_inference_prompt_cost` plus `upstream_inference_completions_cost`
  when both are given

These fields can arrive separately. A fee with neither a positive upstream
total nor both parts leaves the whole bill unknown, including the token
counts. So does `is_byok: true` without a `cost`. The table cannot substitute
for either.

## Streams, failures and retries

[Transport](https://github.com/draht-dev/ader/blob/main/crates/llm/src/http.rs) follows no redirects. Timeouts are
10 seconds for connection, 120 seconds for uploading the body and 60 seconds
per read. Cancellation stops waiting for the worker. A worker blocked in
I/O may keep its connection and request in memory until the operation ends
or times out.

### What counts as a clean end

[SSE](https://github.com/draht-dev/ader/blob/main/crates/llm/src/sse.rs) accepts CR, LF and CRLF. Each line must be
UTF-8. A single line or an event's data over 16 MiB fails. A bare `data`
line supplies an empty data field. Except for Chat Completions' `[DONE]`
marker, an event payload must be one strict JSON object. Duplicate members,
a byte order mark, unsupported nesting or numbers and wrong types in fields
the adapter consumes are malformed.

| Stream | Expected end |
| --- | --- |
| Messages | `message_stop`. A successful response also needs a stop reason. |
| Chat Completions | `[DONE]`, or a finish reason followed by end of body. A successful response needs a finish reason even with `[DONE]`. |
| Stream error | The error must be the last event. Chat Completions also accepts a trailing `[DONE]`. |

After an explicit terminal marker or error, the same parser checks up to
two seconds or 64 KiB of tail, whichever comes first. The bound starts at
the end of the event and includes already buffered bytes. Comments, blank
lines and silence are fine. Bytes beyond the bound are ignored.

Unexpected events, a partial line or event, broken framing, a disconnect
before a clean end, cancellation during a response or a detected content
length mismatch leave an unknown bill. An interim usage report cannot settle
it. A successful HTTP status without usable stream usage is no evidence
of zero tokens, even if the only chunk specified a role.

A well-formed stream can still contain conflicting finish reasons or
ambiguous tool fragments. ader reads through the terminal event to preserve
valid usage, then rejects the turn. Malformed input or an unclean end
overrides any such bill.

### HTTP errors

| Status | What to check |
| --- | --- |
| 401 | Check the [credential for the selected provider](../README.md#providers). For Anthropic, a configured `ANTHROPIC_API_KEY` takes precedence over `ANTHROPIC_AUTH_TOKEN`. |
| 404 | Check the model ID in `--model` or `model.use` and the provider's base URL. |
| 429 | Wait before starting another task. ader may already have tried the request three times. See [retry decisions](#retry-decisions). |

At most 64 KiB of an HTTP error body is read for classification. If it is
too large or cannot be read completely, only the status is used and the bill
is unknown. Cancellation while reading also leaves the bill unknown.

A complete body claiming `application/json` or a `+json` type must be one
strict JSON object. Without that type, a leading `{` or `[` after whitespace
and an optional byte order mark also selects JSON handling. A byte order mark
then fails parsing, as do an array or duplicate keys. Other bodies, such as
an HTML gateway error, count as text with no usage charge. See
[credential handling](security.md#credentials-and-redaction) for masking.

### Retry decisions

Rate limits, overload, server errors (5xx) and network errors can trigger
up to two retries. A provider spend limit stops the request immediately.
The default waits are 0.5 and 1 second. A usable
`Retry-After` replaces the delay up to 60 seconds. Retry requires no
delivered output, no unknown token bill and room in the token allowance
after all billed attempts. Text, reasoning, a tool fragment, a legacy
function call or a finish reason can establish output even in a chunk
that also reports an error. When retryable failures consume the allowance,
the task stops for budget exhaustion. Other provider failures normally
remain errors.

## When tools run

Tool calls are assembled after the stream ends. The agent checks **every
call before running any**. Each must name `codemode` and supply exactly
one JSON object with only a string `code` property. Blank arguments,
duplicate keys, multiple values, scalars and schema violations all fail.
If the calls are unambiguous but one fails validation, none runs and
every call gets an error result so the model can correct the turn.
Malformed argument text is replaced by an empty object for replay.
This preflight does not roll back a script that fails at run time.

### Chat Completions

Only choice zero supplies the answer. Two entries for it in one chunk are
ambiguous. A completion ID must be a string and cannot change. Content-free
annotation chunks with an empty ID, as sent by Azure, are exempt. A chunk
with content and an empty ID still establishes an identity.

[Assembly](https://github.com/draht-dev/ader/blob/main/crates/llm/src/assemble.rs) preserves the order of first
fragments and appends argument strings with their whitespace. An object
argument is serialized. A supplied tool type must be `function`.

- With indexes, every fragment must have one. An index can have only one
  ID and name, and the same ID cannot belong to two indexes. LM Studio can
  split the name. Its pieces are joined while they spell the start of the
  offered tool's name and no arguments have arrived.
- Without indexes, an ID opens or continues that call. An ID alone still
  opens a call. A keyless fragment, even one containing only extra data,
  must continue the sole open call, or start a named call if none is open.
  A later ID cannot retroactively identify an earlier fragment.
- Completion of an argument value includes scalars. A second payload on
  the same identified call gives invalid argument text. Conflicting
  identities, missing names, conflicting extras, ambiguous placement
  or a call fragment after the finish reason instead reject the turn.
  An empty object after the finish reason is ignored.
  Missing IDs are generated without colliding with supplied or prior IDs.
  Repeated equal extras and empty objects can be merged.

Complete calls can run on `tool_calls`, `stop` or Together's `eos`. Some
compatible servers finish tool turns with a plain stop. A nonempty
`delta.refusal`, `content_filter`, `length`, `error`, deprecated
`function_call`, conflicting reasons or an unknown reason with calls
prevents execution.

### Messages

Events need a string `type` matching any `event:` line. The first regular
event must be a single `message_start` with no content or stop reason. An
error may come first. Block starts use successive indexes. Duplicate stops,
a delta for a closed tool, wrong field types or invalid indexes make the
stream malformed. Tool IDs, names, text and `partial_json` must be strings,
and starting tool input must be an object. A thinking block must start with
a string `thinking`, which can be empty.

A repeated tool ID, a nonempty starting input followed by streamed input,
a tool start, input or stop after the stop reason, or conflicting stop reasons prevent
execution. Only `tool_use` can authorize a tool turn. Refusals discard
calls and `max_tokens` can leave a tool input cut off. A `pause_turn`
without calls allows up to five consecutive resends.

Unknown event types while a tool is open and unknown deltas carrying data
fail the stream. Outside a tool, a new delta containing only its type can
be ignored. **Server tools are unsupported.** A `server_tool_use` block
with `input_json_delta` fails with unknown billing. ader never requests
these tools.

## Replay and opaque content

The next request carries the assistant's blocks and tool results. Signed
and opaque content is replayed as parsed JSON values. Key order and escape
spelling can change. Numbers outside the integer representation can lose
precision when parsed as a 64-bit float. For example,
`18446744073709551617` becomes `1.8446744073709552e+19`.

Claude models since 5.5 can refuse a request with HTTP 400 if anything before
a thinking block has changed. ader therefore reads `AGENTS.md`, skills and
`ader.toml` once per session and only appends to the history. It may drop the
thinking of the last answer, which is allowed, if that answer was cut off.

- Messages leaves blank text blocks out, because the API refuses them even
  beside a tool call of its own answer. An answer of blank text alone is not
  sent. It preserves thinking, signatures and redacted thinking. A gateway's
  `reasoning_delta` on a thinking block appends thinking text. Citations
  join the text block. Compaction deltas supply `content` and
  `encrypted_content` on the compaction block.
- Chat Completions preserves DeepSeek's `reasoning_content` even when
  empty, and Gemini's `extra_content` including `google.thought_signature`
  on the message and individual calls. vLLM's `reasoning` is separate.
  It is omitted on replay when `reasoning_details` are present.
- OpenRouter reasoning details keep their order. Consecutive text or
  summary fragments of the same kind can merge when their explicit
  indexes agree or one is absent. Null text cannot erase prior text.
  A signed `reasoning.text` entry without text gets an empty string.

Masking a signed block could invalidate it. If a configured credential is
found in opaque content on arrival, including reasoning that would be
omitted on replay and the `encrypted_index` of a citation, the agent stops
before running any tools or returning a final answer.
