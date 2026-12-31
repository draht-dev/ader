# The prompt cache

Every request repeats the whole conversation. A provider that still has the beginning in its cache
charges a fraction for it, so the cache decides most of what a long task costs. ader keeps the part it
repeats byte for byte the same, says when that failed, and shows what it was worth.

## Look at your numbers

```sh
ader --cache-report
ader --cache-report --mode json
```

The report reads `.ader/costs.jsonl` of the project (`-C <dir>` for another one). It sends nothing and needs no key.
It groups the requests by provider, model, [role](router.md) and task. A task is one prompt; the text
report shows the last ten, the JSON all.

| Column | Meaning |
| --- | --- |
| hit rate | `read / (read + written + uncached)`: the share of all input that came from the cache. |
| turn 2+ | The same without the first turn of each task. The first request of a conversation can read the prefix at most. |
| read, written, uncached | Input tokens. |
| saved | What the same tokens would have cost at the plain input price, less what they did cost, and the share of the whole cost including output. Below zero if writing to the cache cost more than reading saved. |

A hit rate measures the task as well as the cache: a turn that brings a large new file has a low rate even if everything sent
before was read back. Whether the cache works is what the list of misses below the table says.

A request whose provider reports no cache count is in no rate; for Anthropic that includes a missing count of written tokens. "Saved" needs a price table, which ader has for
Anthropic and OpenAI models.

### Misses

| Reason | Meaning | What to do |
| --- | --- | --- |
| `first_request` | The log's first request to this model. | Nothing. |
| `expired` | The last request is longer ago than the cache lives. | See [the lifetime](#lifetime). |
| `prefix_changed`, between tasks | A task began with another prefix while the old one was still cached. | Expected after a change of the ader version, `ader.toml`, `AGENTS.md`, skills or tools. If you see it without one, something in the prompt changes by itself. |
| `prefix_changed`, `history_changed`, in a conversation | ader sent something else than before. | Neither should happen. ader also warns on stderr when it does. An MCP server that changes its tools can cause the first; otherwise [report it](https://github.com/draht-dev/ader/issues). |
| `model_changed` | Another model of the role answered. | Caches belong to one model. |
| `unexplained` | The same bytes were sent in time, but the provider did not have them. | Nothing you can change. |

Within a conversation ader compares each request with the one before. Anthropic has to read back all that
the request before left in the cache; the others cache by themselves and in steps, so there it is a miss only if a
request reads less than the one before. Between tasks only providers that report cache writes are compared, and only the first request
of each task: a retry is not.

`turn.cache_miss` in the [event stream](events.md) and `cache_miss` in the session log and the
[cost log](router.md#cost-log) say the same for a single request.

### Measure it live

[`evals/cache/live.sh`](https://github.com/draht-dev/ader/tree/main/evals/cache/live.sh) runs one session with several prompts, a switch to another
model and back, and a pause of your choice against the real API, and prints this report. It needs a key.

## Lifetime

Anthropic keeps a cached prompt for five minutes after its last use. For an hour instead:

```toml
[model]
cache_ttl = "1h"
```

or `--cache-ttl 1h` for one run. Every use starts the time again, with either value.

| | `5m` | `1h` |
| --- | --- | --- |
| Writing to the cache | 1.25 × the input price | 2 × the input price |
| Reading from it | the same | the same |

- **Leave `5m`** for tasks that run through. Turns follow each other within seconds, so an hour only makes every
  write more expensive.
- **Take `1h`** for sessions where you think for 5 to 60 minutes between prompts. Without it the whole conversation is
  written again after each pause. The report shows this as `expired`.

Other providers choose the lifetime themselves and ignore the setting.

## Switching models

A cache belongs to one model. In the [line mode](repl.md#choosing-a-model) each model therefore keeps a conversation of its own:
after `/model` to another one and back, the old conversation goes on unchanged and is read from the cache if
it has not expired.

## Measured

From the session logs of live runs on 2026-12-27 with ader 0.1.0-alpha.1: 13 coding tasks and four limit
checks, up to three times each, effort `low`, cache lifetime five minutes.

| Model | Tasks | Requests | Hit rate | Turn 2+ | Saved | Misses after turn 1 |
| --- | --- | --- | --- | --- | --- | --- |
| Claude Haiku 5.5 | 90 | 320 | 76.4% | 73.4% | 47% | 0 of 230 |
| Claude Sonnet 5.5 | 89 | 273 | 83.7% | 80.5% | 58% | 0 of 184 |

The same Haiku model through Anthropic's OpenAI-compatible endpoint (3 tasks, 13 requests) reported no cache
counts at all, so nothing is known there. Use `anthropic/…` for Claude models.
