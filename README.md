# ader

A fast, minimal coding-agent harness in Rust. The model sees exactly **one tool:
`codemode`**. It writes JavaScript that runs in a capability-free sandbox and
reaches the outside world only through the host functions the project allows in
`ader.toml` (`fs.read`, `fs.write`, `exec`, `net.fetch`, MCP namespaces). There
are no separate read, write, edit or bash tools.

ader is a standalone product. It stays compatible with
[draht](https://github.com/draht-dev/draht) where that is cheap: a draht-style
`--mode rpc`, reading `.draht/router.json` and `.draht/mcp.json`, and shared
codemode conformance fixtures.

> Status: scaffold. Plan, scope and milestones:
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

Credentials in errors: every error text of the OpenAI-compatible and Anthropic providers has the key (as set and
whitespace-trimmed) replaced by `[redacted]` before it is built, the session redactor also knows trimmed forms, and
a base URL with userinfo, a query or a fragment is refused (and never quoted). `OpenAi`'s `Debug` omits the key.

Accounting is per call: every provider call (each response, and each failed or cut-off call that reported usage) gets
its own record in the session log (`assistant` or `failed_call`, with usage, `cost_usd` and `billed_tokens`). The task
cost is the sum of the calls' own costs (price tiers apply per call), and is null only if a billed call's cost is
unknown (`cost_unknown_calls` in the summary says how many). Token budget: a provider that sends only `total_tokens`
is counted by it; a call with no usable count at all **fails closed**: ader stops before running anything more
(exit 3, `budget_exceeded`, "token usage is unknown"), because `budget.tokens` could not be enforced. The measurements
stay null. A final answer without usage is still delivered.

A turn whose `finish_reason` is `error`, unknown (with tool calls) or changes later (`length` then `stop`) never runs
its tool calls; `delta.refusal` is a refusal. OpenRouter's `reasoning_details` are kept in order and replayed on the
assistant message. For api.openai.com the completion limit is capped per model (gpt-4o: 16384) and `reasoning_effort`
is sent only to o-series and gpt-5 models.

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
