# Event stream and RPC protocol

`ader --mode json` and `ader --mode rpc` write JSON Lines to stdout: one JSON object per line,
terminated by LF. Human-readable logs (progress lines, warnings, the summary) go to stderr only,
and stdout carries nothing but these records. Read stdout by splitting on LF only; do not use a
reader that also splits on U+2028 or U+2029, which may occur inside JSON strings.

Schema version: every record has `"v": 2`. The version changes only for incompatible changes.
New event types and new fields are not incompatible, so readers must ignore what they do not
know. Version 2 made the counts of `turn.usage` and `task_end.usage` nullable (a count the provider
did not report is `null`, not 0): a reader that only handles numbers must be updated. Version 1 had
numbers only.

## Events

Every event has `v`, `type` and `time` (RFC 3339 UTC, milliseconds). In rpc mode, events of a
task also carry `id`, the request id of its `prompt` (omitted when the prompt had none).

Order within one task: `task_start`, then per model turn a `turn` (and `text_delta` while the
answer streams), per script a `script_start`, its `host_call`s, a `script_end`, and at the end
`final_answer`, `error` (only if the task failed) and `task_end`. `warning`, `retry`,
`model_fallback` and `budget_exceeded` can appear anywhere in between.

| `type` | Fields | Meaning |
|---|---|---|
| `task_start` | `ader_version`, `role` (or null), `provider`, `model` (bare id; for a role its first model), `effort` (or null), `max_tokens`, `budget` `{tokens, script_s}` | The task begins; the limits it runs under (after global and project config and command-line overrides). |
| `text_delta` | `text` | A piece of the model's text, as it streams. |
| `turn` | `turn` (from 1), `provider`, `model` (bare id: who answered), `usage` `{input, output, cache_read, cache_write}` (a field the provider did not report is `null`), `cache_hit_rate` (or null), `cache_miss` (null, or `{reason, expected, read}`: the request read fewer tokens from the cache than the one before had left there, see [cache.md](cache.md#misses)), `cost_usd` (or null: unknown price) | One model response was received. Usage and cost are for this response. |
| `model_fallback` | `turn`, `from`, `to` (`provider/model`), `reason` (`overloaded`, `not_configured`, ...), `error`, `skipped` (a list of `{model, reason, error}`: models between the two that could not take over) | `from` gave no answer for this turn and `to` is asked next. Only with a role; the reasons are in [router.md](router.md). |
| `retry` | `turn`, `model` (`provider/model`), `reason` (as in `model_fallback`), `wait_ms`, `attempt` (the one that comes next, from 2), `attempts` (how many there are at most) | A request failed and ader waits before it sends it again, because the provider asked for that. Only for a wait of more than one second. |
| `script_start` | `index` (from 1) | A codemode script starts. A malformed tool call from the model also counts as a script and fails at once. |
| `host_call` | `script`, `function` (`fs.read`, `exec`, ...; `@net` for a network connection made inside a call, see [network.md](network.md#audit-log)), `args`, `outcome` (`ok`, `violation`, `error`), `violation` (`policy`, `budget`, `deny`, `changed`, or null), `rule` (e.g. `allow.write`, or null), `duration_ms`, `seq` | A host call of script `script` finished. `seq` is the call's invocation number in the task, from 1, in the order the script made its calls (a call refused or skipped before it reached the host keeps its number, so `seq` can have gaps, but never repeats); it is the same number as the `seq` of the call's line in `.ader/audit.jsonl`. A call refused for capacity while the host is slow to record earlier refusals may have to wait for room; if the time limit or a cancel ends that wait, the call is treated like one made after the script was stopped: it gets no number and no event or audit line. Every other refused call is reported like any other call: it has one event, under the same 10,000-event cap (past it the call is counted in `host_calls_dropped` instead), and one audit line while the audit log is on and below its size cap (a `log_full` line ends it). A refused call to a name the host does not have is recorded with the function `(unregistered) <the first 256 bytes of the name>`, never under a registered function's name. `args` is the audit log's compact form: no file contents, long arrays cut, secrets replaced by `[redacted]`. |
| `events_truncated` | `script`, `last_seq` | The script made more than 10000 calls and reporting stopped: calls that finished after the last reported one are not reported as events (they are still enforced, and written to the audit log while it is available and below its own cap). `last_seq` is the `seq` of the last `host_call` event sent: a position in the event stream, not a cutoff in invocation order. Events come in completion order, so a call with a lower `seq` than `last_seq` may be among the unreported; the count is in `host_calls_dropped`. The audit log has those calls only while it is available and below its own size cap (after a `log_full` line it has no more), so it is not a guaranteed way to recover them. Sent once, right after the last `host_call` and before `host_calls_dropped`. |
| `host_calls_dropped` | `script`, `count` | The script made more than 10000 calls; this many were not reported (they are still enforced, and in the audit log while it is available and below its cap). |
| `script_end` | `index`, `ok`, `duration_ms`, `error` (first line, redacted, or null) | The script ended. |
| `budget_exceeded` | `rule`, `used`, `limit` | A budget of the whole task is used up; the task ends with exit code 3. `rule` is `budget.tokens` (`used` and `limit` in tokens) or `budget.task_min` (in whole minutes). A budget for host calls does not end the task: the refused call is a `host_call` with `violation` `budget`. |
| `warning` | `message` | A problem that does not stop the task (session log, audit log or cost log cannot be written; `.draht/router.json` has fields ader ignores; programs run under Landlock because bubblewrap cannot be used; ader [moved names away](sandbox.md#names-that-ader-moved-away) that were new after a program). |
| `final_answer` | `text` | The model's final answer (also for tasks that end in an error, if there is partial text). Not sent when empty or only whitespace. |
| `error` | `message`, `exit_code` | The task failed (`exit_code` is the task's), or, in json mode, ader could not start (wrong project folder, config error, missing credential, unknown provider, empty task) and `exit_code` is the process exit code. |
| `task_end` | `exit` (`ok`, `error`, `budget_exceeded`, `cancelled`), `exit_code` (as ader exits after it: a cancelled task has 130, after a hangup 129), `turns`, `scripts`, `scripts_failed` (these three are `null` only when the task thread panicked), `usage` (totals; a field is `null` when any response left it unknown), `cost_usd`, `cache_hit_rate`, `session` (path or null), `error`, `role` (or null), `models` (a list of `{model, turns}`: the models that answered, in order), `fallbacks` (how many `model_fallback` events there were) | Last event of a task. After a panic of the task thread `role`, `models` and `fallbacks` are `null`. |

Notes:

- `host_call` events of a script are written when the script ends, just before its
  `script_end`, in completion order: the call that finished first comes first. Calls a script
  runs in parallel (`Promise.all`) can therefore appear out of invocation order. `seq` normally
  follows the order in which the script made its calls. A skipped call still used its number,
  so `seq` can have gaps but never repeats. There is one exception to invocation order. If a
  host panics while numbering a refused call, the pipeline assigns a number when it records
  the refusal. A later call may already have a lower number. The event and audit line still
  agree. A call the engine refused because too many calls were waiting for an answer is numbered and
  reported like any refused call (`outcome` `error`, no `args`); only a call made after the script
  was already stopped, or one whose wait for room to be reported was ended by the time limit or
  a cancel, has no number. The audit log lists the same calls in the same order with
  the same `seq`. Match events and audit lines by `seq`: their positions agree only until one of
  the streams reaches its cap, which is `events_truncated` for events (after 10000 calls of a
  script) and a `log_full` line for the audit log.
  They are not live: a long `exec` shows up after the script.
- A `warning` names the affected log (`.ader/audit.jsonl` or `.ader/costs.jsonl`) if a second hard link
  stops logging for the task. If ader cannot clear group or other permissions, a `warning` gives the
  mode and the reason, and logging continues. Each problem is reported once per log per task.
- Redaction. One rule for every event: each configured provider credential (all provider variables ader
  read, not only the active provider's) is replaced by `[redacted]` in every string of every event,
  including `text_delta`, `final_answer`, `script_start`/`script_end`, `warning` and errors. `host_call.args` and
  script errors also use the redaction of the audit log. A key split across `text_delta` events is masked:
  ader holds back the last bytes of a streaming text until they cannot start a key, so a delta can arrive
  later than the model wrote it, and the held-back bytes are flushed at the end of the response. The same
  rule applies to object keys (a credential used as a property name is masked). ader's own words are
  safe because a secret must be at least 16 bytes and may not equal one of the protocol words or be a part of one (a fixed list, see
  README: a credential that is one, or a substring of one, is refused at start, a heuristic secret equal to one is not masked). Every line passes one
  sink before it is written, so ids ader echoes (`task_end.session`, an rpc request `id`) and startup errors that
  quote the model string are masked as well. Credentials that overlap or touch become one `[redacted]`.
- Usage. Unknown is not 0: a count the provider did not report is `null` in `turn.usage` and
  `task_end.usage`, as in the session log (OpenAI reports no cache writes, so `cache_write` is `null`;
  a server without usage gives four `null`; a call with only a total gives four `null`; Anthropic's `cache_read` and `cache_write` are `null` when the API left that count out). A measured zero stays `0`.
  A total is `null` as soon as one response of the task left that field unknown. A request that was cancelled after it
  went out leaves all of them unknown, and `cost_usd` too. A task that ran no model call
  (a startup failure inside rpc) reports zeros: nothing was left unmeasured.
- Provider errors. `error.message`, `script_end.error` and the session log have the configured provider
  credentials (`ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `OPENAI_API_KEY`, `OPENROUTER_API_KEY`,
  `OPENAI_COMPAT_API_KEY`, as set and trimmed) replaced by `[redacted]`, wherever they occur (a key must be at
  least 16 bytes; ader refuses to start with a shorter one of any provider, active or not, and a keyless local server
  leaves the variable unset).
- `time` is when the record was written, not when the call began.
- Paths in records (`task_end.session`, `get_state.projectRoot`) are JSON strings; bytes that are not valid UTF-8 are replaced by U+FFFD.

## `--mode json`

`ader --mode json -p "<task>"` runs one task like text mode, with the same flags and exit codes
(0 done, 1 error, 2 usage or a project file that loosens the global one, 3 token or time budget
exceeded, 129 hangup, 130 cancelled), and writes the events above. stdout holds only events; the
final answer is the `final_answer` event, not a bare text line.

## `--mode rpc`

`ader --mode rpc` takes no `-p`. It reads commands from stdin, one JSON object per line, and
writes responses and events to stdout. Other flags (`-C`, `--model`, `--effort`, `--no-session`)
apply. Config (global and project) is read once at start.

One task runs at a time. The prompts of one process share a conversation, as in [line mode](repl.md):
the model sees the earlier prompts and answers, and budgets count per prompt. `new_session` starts a
fresh one. Each prompt has its own session log unless `--no-session`.

### Commands

Every command is `{"id": "<optional string>", "type": "<command>", ...}`. A response repeats
the `id`. Responses and events can interleave; correlate by `id`.

| Command | Fields | Response `data` | Behaviour |
|---|---|---|---|
| `prompt` | `message` (string, non-empty) | `{"disposition": "started"}` | Starts a task. The response means accepted; the task's events follow, tagged with this `id`, ending with `task_end`. |
| `abort` | none | `{"aborted": true}` when the task ended cancelled, else `{"aborted": false}` (no task running, or the task finished before the abort took effect) | Cancels the running task only, not the process. If a task runs, the response is sent after its `task_end`. |
| `new_session` | none | `{"cancelled": false}` | Starts a fresh conversation for the next prompt. Fails with `busy` while a task runs. |
| `get_state` | none | `{"model", "role", "effort", "isStreaming", "promptId", "tasksRun", "projectRoot"}` | `model` is `provider/id`, with a role its first model; `role` is null without one; `isStreaming` is true while a task runs, `promptId` its request id (or null). |
| `shutdown` | none | `{}` | Cancels a running task, waits for its `task_end`, answers, and exits 0. Every `shutdown` request received before exit is answered. |

Response:

```json
{"v":2,"id":"req-1","type":"response","command":"prompt","success":true,"data":{"disposition":"started"}}
{"v":2,"id":"req-2","type":"response","command":"prompt","success":false,"error":"a task is already running; abort it or wait for its task_end","code":"busy"}
```

A failed response has `success: false`, a human `error` and a stable `code`:

| `code` | When |
|---|---|
| `parse_error` | The line is not JSON, has no string `type`, or `id` is present but not a string (`null` included) or longer than 1024 bytes. Sent with `command: "parse"` and no `id`. |
| `line_too_long` | A line is over 1 MiB (1048576 bytes; CR and LF are not counted). It is discarded through its LF (or EOF) and answered once, with `command: "parse"`. |
| `unsupported` | Unknown command (including draht commands ader does not have). |
| `invalid_request` | `prompt` without a string `message`, or an empty one. |
| `busy` | `prompt` or `new_session` while a task runs. |
| `shutting_down` | `prompt` after `shutdown` or a signal. |

Blank lines (empty or only whitespace) are ignored and get no response. Commands are read at most 16 ahead of the one being handled; beyond that ader stops reading stdin, so a client that does not read stdout is held back instead of growing ader's memory. The same holds for `abort` and `shutdown` requests waiting for an answer: at 64 of them ader stops reading until the task ends and answers them (request ids are limited to 1024 bytes for this reason).

A `task_end` is published only after the process is idle again: a command sent after reading it never sees `busy`, a stale `get_state` or a wrong `abort` answer.

Leaving (`shutdown`, a signal or EOF): once no task runs, ader still handles every command it had already read from stdin: `shutdown` is answered, `prompt` gets `shutting_down`, `abort` and `get_state` their normal answer. Lines that arrive later are not read.
End every command with LF. A last line without LF counts as read only if stdin had already
reached EOF when ader read it; if the client closes stdin after that read, the unterminated
line may go unanswered.

Closing stdin is an orderly shutdown: a running task finishes first, then ader exits 0.
SIGINT and SIGTERM cancel the running task, write its `task_end` and exit 130; SIGHUP exits
129. A second SIGINT or SIGTERM ends the process at once, a repeated SIGHUP does not. Output that the
client does not read can hold up this shutdown, because ader waits until it can write its events; a SIGTERM
after the first signal ends it anyway.

### Compatibility with draht

Framing, `id` correlation, the `response` record (`command`, `success`, `data`, `error`), the
`parse` failure response and the command names `prompt`, `abort` and `get_state` follow draht's
`--mode rpc` (docs `rpc.md` and `rpc-commands.md` of draht-dev/draht). Deviations:

- Every record carries `"v": 2`; draht has no version field.
- Events are ader's, not draht's (`agent_start`, `message_update`, `tool_execution_end`, ...).
  They carry the `id` of the `prompt`; draht's events have no id.
- `prompt` while a task runs fails with code `busy`. draht queues it (`streamingBehavior`);
  ader has no queue. `images`, `streamingBehavior` and other `prompt` fields are ignored.
- Failed responses add `code`.
- `shutdown` is ader's; draht shuts down on stdin EOF only (ader does that too).
- Not implemented, answered with `unsupported`: `steer`, `follow_up`, `clear_queue`,
  `get_messages`, model and thinking commands, queue modes, `compact`, retry,
  `bash` and the extension UI records.
- `new_session` takes no `parentSession` and never answers `cancelled: true`.
- `get_state` has its own field set (draht's `model` is an object; ader's is a string).
- `abort` answers `{"aborted": ...}` data; draht answers without data.

If a task thread fails unexpectedly, the client gets an `error` event and a `task_end` with exit `error`, `turns`, `scripts`, `scripts_failed` and every `usage` field null (what the task did and billed before it failed is not known).
