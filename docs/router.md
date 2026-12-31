# Roles, fallback and the cost log

A role is a name for a chain of models: the first one answers, and if its provider cannot, the next one takes over.
Roles are read from draht's `.draht/router.json`. Every request to a model, with or without a role, writes one line to
`.ader/costs.jsonl`.

## Choosing a role

`model.use` in `ader.toml` and `--model` take a model or a role:

- `provider/model` (with a slash) is a model: `anthropic/claude-haiku-5-5`, `openrouter/vendor/model`.
- A name without a slash is a role: `implement`. It starts with a letter or a digit and has letters, digits, `.`, `_`
  and `-`.

So one can never be taken for the other. The router file is read only for a role; without one it may be missing or
broken and nothing changes.

`model.effort` (or `--effort`) and `model.max_tokens` apply to every model of the chain. draht's file has no field for
the effort.

## `.draht/router.json`

```json
{
  "implement": {
    "primary": { "provider": "anthropic", "model": "claude-opus-5-6" },
    "fallbacks": [
      { "provider": "anthropic", "model": "claude-haiku-5-5" },
      { "provider": "openrouter", "model": "deepseek/deepseek-v3.2" }
    ]
  },
  "quick": { "primary": { "provider": "openai", "model": "gpt-5-mini" }, "fallbacks": [] }
}
```

| Field | Meaning |
|---|---|
| `<role>.primary` | The model that is asked first. Required. |
| `<role>.fallbacks` | The models after it, in order; at most 15, none twice. `[]` for none. |
| `provider`, `model` | As in `provider/model`. Both required. |

The format is draht's, so one file serves both. ader differs in these points:

- `fallbacks` may be left out. draht refuses such a file, and also a model its registry does not have; ader takes any
  model id.
- Only the project's file is read, not `~/.draht/router.json`, and there are no built-in roles.
- Only the role in use has to be valid.
- A provider ader does not have (`google`) is passed over like one without a key.
- Of a name that comes twice in one object the last one counts.

**The file is untrusted input.** It chooses among models and nothing else. Base URLs, headers and keys come from the
environment (README: Providers). ader ignores every other field, for example `baseUrl`, `headers`, `apiKey` or
`effort`, and names it in one warning per task, without its value. A symbolic link at `.draht` or at the file is not
followed.

What a cloned project can do is choose, among the providers your environment is set up for, which one gets the task and
at what price. That is a key, or for `openai` and `openai-compat` a base URL alone. `model.use` in its `ader.toml` can
do the same.

A missing or unreadable file, an unknown role, an empty chain, or an entry without `provider` or `model` ends ader with
exit code 1 before any request. The message names the file and the field:

```
.draht/router.json: implement.fallbacks[0].model: missing
```

## When the next model takes over

The next model takes over when the current one gave no answer because of its provider. The `reason` is one of:

| `reason` | What happened |
|---|---|
| `not_configured` | The environment lacks the key or base URL the provider needs, or ader does not have the provider. No request was made. `openai` needs no key when `OPENAI_BASE_URL` is set, and `openai-compat` needs only its base URL. |
| `rate_limited`, `overloaded`, `server_error`, `unreachable` | HTTP 429; 529 (with OpenAI-compatible providers 503 too); any other 5xx; no connection. Only after ader's own retries: at most 3 requests per model and turn. |
| `timeout` | HTTP 408. |
| `not_found` | HTTP 404: the provider does not have the model. |

In every other case the task ends as it does without a role. These are the ones you may not expect:

- a refusal: it is an answer
- a used-up token budget, a cancel, or an error in ader
- a refused key (401, 403), or a spend limit or quota: you have to see those
- a request the provider rejects (400, 413)
- a failure after any part of an answer arrived, thinking included, whether or not it was shown: what the provider bills
  for it is not final. ader may still ask the same model again, as without a role.

A provider that is set up wrongly (a malformed base URL, a key that is too short) is an error at the start, wherever it
is in the chain. Only `OPENROUTER_BASE_URL` is not looked at while the key for it is missing.

The place in the chain only moves forward. A model that has answered keeps the task until it fails, which keeps its
prompt cache, and a model that failed is not asked again in that task. The next task (`--mode rpc`) starts at the front.

So does the next prompt of the line mode ([repl.md](repl.md)). Its conversation may hold an answer of another model that
the first one cannot take back (see below). Then the first model is not asked: it is passed over with the `reason`
`not_replayable`, and the prompt goes to the next model that can continue, at the latest to the one that answered last.

Only the turn that failed is asked again. Turns before it are in the history with their results, so a script that ran
never runs a second time.

### The history has to fit the next model

After the first completed turn the next model has to continue a conversation another model began. ader passes it on
only if nothing in it is lost:

| From | To | Rule |
|---|---|---|
| any | any | Before the first completed turn there is nothing to convert. |
| Anthropic | Anthropic | The history is sent unchanged, signed thinking included. Anthropic documents this for a change of model: the API leaves out thinking the new model cannot read, for that request, without an error. The new model may therefore answer without its predecessor's reasoning. |
| anything else | a different model | Only if every turn is plain text and tool calls, which both formats hold whole. |

Thinking and other blocks bound to their model (`thinking`, `redacted_thinking`, `reasoning`, `reasoning_details`) have
no place in another provider's format. ader does not drop them. It passes over that model with the reason
`not_replayable`, and if no other is left the task ends with exit code 1:

```
API overloaded (HTTP 529) (anthropic/claude-opus-5-6: no model of role `implement` is left to take over:
openrouter/deepseek/deepseek-v3.2: the conversation holds a `thinking` block that only its own model can take back)
```

So for models that think, put a second model of the same provider into the chain: across providers they fall back in
practice only on the first turn. Within `openai`, `openrouter` and `openai-compat` the plain rule holds too, because
their reasoning blocks are bound to a model. A paused turn (`pause_turn`) is never passed on. Neither is a tool call
whose id the other provider would refuse, for example because a credential in it was masked.

### Budget and totals

What a failed model billed counts towards `budget.tokens`, and towards the totals of the task. The rest of the budget
decides whether ader sends a retry or another request. It does not limit the answer, which is counted when it has
arrived: a task can end above its budget, as it can without a role. Two things end the task instead of a fallback:

- The budget is used up.
- The failed request was billed but the provider gave no token counts, so the budget could not be enforced for the next
  model. The token counts of the task are then unknown (`null`). Its cost is unknown too, unless the provider reported
  one: that is kept.

A failure for which the provider reports no bill at all counts as nothing, as it does without a role. A request that was
cancelled after ader had handed all of it to the connection has an unknown bill.

## Who answered

| Where | What |
|---|---|
| Session log | `role` and `models` (the chain) in the `session` line; `provider` and `model` in every `assistant` and `failed_call` line; a `model_fallback` line per change; `role`, `models` (turns each model answered) and `fallbacks` (their number) in `summary` |
| JSON events | `task_start.role`, `turn.provider`, `turn.model`, `model_fallback`, `task_end.role`, `task_end.models`, `task_end.fallbacks` ([events.md](events.md)) |
| stderr | a line per change, and in the summary: `role implement, turns answered by openrouter/deepseek/deepseek-v3.2 (2), no answer from anthropic/claude-opus-5-6 (overloaded)` |

## Cost log

`.ader/costs.jsonl` has one line per request to a model. A call that ader sent three times has three lines, and so has
one that found no connection three times. A model that was passed over has none, and neither has a request that was
cancelled before ader had handed all of it to the connection: the rest is not sent, and nobody answers a request without
its end. If the connection breaks right after that point, the line stays, with an unknown cost, although the provider may
not have the whole request.

```json
{"v":1,"type":"call","time":"2026-12-26T10:00:00.000Z","run":"20261226T095958Z-1da764c4","role":"implement","provider":"anthropic","model":"claude-haiku-5-5","turn":2,"attempt":1,"outcome":"ok","usage":{"input":100,"output":20,"cache_read":300,"cache_write":0},"billed_tokens":420,"cost_usd":0.000023,"prefix_hash":"899b…","cache_hit_rate":0.75,"cache_ttl":"5m","cache_miss":null}
```

| Field | Meaning |
|---|---|
| `time` | When the request ended. |
| `run` | The task: the name of its session log without `.jsonl`. |
| `role` | `null` without a role. |
| `turn`, `attempt` | The turn the request was for, and its number among all requests for that turn, whichever model got them. |
| `outcome` | `ok` if the model answered (a refusal is an answer too), a reason from the table above, or `auth`, `spend_limit`, `invalid_request`, `api_error`, `stream_error`, `cut_off`, `cancelled`. |
| `usage` | `null` for a count the provider did not report in its bill. A request that failed without a bill has zeros. |
| `billed_tokens` | What the request counts towards the token budget; `null` if unknown, 0 without a bill. |
| `cost_usd` | `null` if unknown, 0 without a bill. |
| `prefix_hash` | The prompt prefix, as in the session log. Requests to one model with the same hash can share a cache. |
| `cache_hit_rate` | The share of the input that was read from the cache; `null` if unknown or without input. |
| `cache_ttl` | The [cache lifetime](cache.md#lifetime) that was asked for. Only Anthropic uses it. |
| `cache_miss` | `null`, or `{reason, expected, read}` if the request read less from the cache than the one before had left there ([reasons](cache.md#misses)). |

`ader --cache-report` [adds the file up](cache.md).
It never holds text of the task, a file, an answer or an error, and credentials are masked as everywhere.

The file is kept across runs and ader never shortens it. One run writes at most 1 MiB, ending with a
`"type":"log_full"` line and a warning if it reaches the limit. `--no-session` writes none.

The cost log gets the same [checks as the audit log](security.md#local-files) before each line. A second hard link
stops cost logging for the task. If group or other permissions are set and ader cannot reset the file
to mode `0600`, logging continues. In either case ader warns once and the task goes on.

## Limits

- ader decides by status code, never by the text of an error. OpenRouter answers an unknown model with 400 and OpenAI
  can answer with 403, and neither starts a fallback.
- An `unreachable` request may have reached the provider before the connection broke. Its bill is then unknown to ader,
  which counts it as nothing.
- A script that may write to the whole project can change `.draht/router.json` for the next run, unlike `ader.toml`. It
  can only choose models with it.
- Runs in parallel append to the same cost log. Lines do not mix on a local file system; on a network file system they
  might.
