# Spike 0: does one tool carry?

Question from [draht-dev/ops#198](https://github.com/draht-dev/ops/issues/198): do
coding tasks work as well when the model sees only `codemode` as with the four
standard tools? Measured with the existing draht codemode before any Rust is written.

## Layout

- `base/` a small TypeScript shop library (money, stock, cart, 8 modules with a
  deprecated logger, a 3000-line access log), `bun test`, all green.
- `tasks/T*/` one task each (T1–T8 from ops#198; T9–T11 are the harder follow-up: dead exports across 120 modules with colliding names, an aggregation over 60 order files, a computed edit in 40 service files; their fixtures are generated deterministically by `lib/t*-gen.mjs` in `setup.sh`): `prompt.txt` (verbatim from ops#198 for T1–T8), `setup.sh`
  (applied before the start commit), `check.sh` (exit 0 pass, 1 fail, 3 SCRATCH: answer correct but new scratch files left; changing any other existing file is a fail),
  `solution.sh` (reference).
- `prepare.sh` fresh workdir per run, committed and tagged `start`.
- `selftest.sh` every check must fail on the start state and pass with the reference.
- `rescore.sh results/<run>/` replays each run's saved diff against the current checks and writes
  `results.tsv.rescored`; `lib/summarize.mjs` prefers it and reports strict `pass` and `answer ok` (PASS + SCRATCH).
- `run.sh` runs tasks × modes × repeats and writes `results/<run>/`.
- `lib/metrics.mjs` turns, tokens, cost and tool calls from draht's JSON events; `lib/metrics-ader.mjs` the same from an ader session log.
- `selftest-ader.sh` plumbing test of the ader modes against `lib/mock-anthropic.mjs` (Messages and Chat Completions) (see below).
- `lib/summarize.mjs` aggregates `results.tsv` files to Markdown.
- `gate.sh` the M1 gate in one command (see "M1 gate run"); `lib/gate-table.mjs` renders its table.
- `tools/` pinned draht (`npm ci` here installs it).

## Modes

| mode | tools | settings |
|---|---|---|
| `std` | `read,bash,edit,write` | none |
| `code` | `read,bash,edit,write,codemode` | `codemode.mode = "only"`: the model sees only `codemode`, the built-ins are reachable as `tools.*` |
| `code0` | `codemode` | same, literal variant |
| `codeh` | as `code` | plus `--append-system-prompt lib/codemode-hint.txt`: compute in the script, no Node, shell only for programs |

Codemode runs need `.draht/permissions.yml` with `codemode: allow`. In draht's
default `auto` permission mode, codemode otherwise asks for approval and headless
runs reject every call. Tool calls inside a script still pass the same gate as in `std`.

### ader modes

| mode | settings |
|---|---|
| `ader` | the Rust agent of this repo (`ader -p`), default config: `hooks.hint = true` |
| `ader0` | same with `hooks.hint = false` (without the five-line "compute in the script" hint) |

`run.sh` writes `<workdir>/ader.toml` (allow.exec, budget.tokens, hooks.hint) before each run; `<model>:<level>` becomes
`--model` and `--effort` (low to max; draht's `off`/`minimal` pass no flag). `ader.toml` and `.ader/` are excluded in the
workdir's `.git/info/exclude`, so neither is a change or a stray file for any check, and the `start` base is the same
for all modes. Results keep the session log as `<id>.jsonl` (read by `lib/metrics-ader.mjs`), plus `<id>.out`, `.err` and `.audit.jsonl`.
In `results.tsv` the `stop` column is the last stop reason, or ader's exit (`budget_exceeded`, `error`) or `timeout` if the run did not end normally.
`input` is the uncached prompt part in both metric scripts (cache reads and writes are separate), so `input + cache_read + output` compares.

Variables: `ADER` (binary, default `<repo>/target/release/ader`; build with `cargo build --release -p ader`),
`ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_BASE_URL` (or the variables of another provider, below), `ADER_TOKENS` (budget.tokens, default 2000000; it counts cache reads),
`ADER_EXEC_WANT` (allow.exec candidates, default `bun git grep rg`, dropped if not on PATH), `RESULTS_DIR`, `SPIKE_WORK`.

`./selftest-ader.sh` starts a local mock of the Messages API, runs `run.sh` in mode `ader` for T1 and checks: row is PASS, 2 turns,
the token and cost columns equal the numbers the mock sent, the session copy exists, key and endpoint reach the mock, the exec list and
effort arrive, `ader.toml` is not in the diff; and a no-op script gives FAIL with `ader0` (hint off). It proves the plumbing.
It proves nothing about model behaviour, real token counts or prices of other models; apart from the B1, B3, B4 and C1 cases it uses T1 only (the checks of the other tasks are covered by `selftest.sh`).

## OpenAI-compatible providers (B2 #10, caching M2 #11)

`run.sh` and `gate.sh` take any model ader knows. The ader modes need the environment of that provider
(`lib/provider-env.sh`; the key is checked before a run starts and never read from `ader.toml`):

| model argument | environment |
|---|---|
| `anthropic/<id>[:level]` | `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN` |
| `openai/<id>[:level]` | `OPENAI_API_KEY` (`OPENAI_BASE_URL` optional) |
| `openrouter/<vendor>/<id>[:level]` | `OPENROUTER_API_KEY` (`OPENROUTER_BASE_URL` optional) |
| `openai-compat/<id>[:level]` | `OPENAI_COMPAT_BASE_URL` (`OPENAI_COMPAT_API_KEY` optional) |

A trailing `:low` to `:max` (or draht's `:off`, `:minimal`) is the level; any other colon belongs to the model id (`vendor/model:free`).

The runners need readable Linux procfs (`/proc/<pid>/environ` and `/proc/<pid>/fd`): they check that their own environment is clean before they start, and refuse to run on a host without it. That is a requirement of the kit, apart from ader itself (which only needs the binary below).

Live acceptance, each one command from `evals/spike0` (needs the ader binary: `cargo build --release -p ader` in the repo root; costs real money):

```sh
# Choose the model first (a placeholder here, not a runnable value), then paste the rest unchanged.
MODEL='openrouter/<vendor>/<model>:low'
# T1 through the OpenAI-compatible provider; compare PASS and turns with the Anthropic row of the same task
OPENROUTER_API_KEY=... ./run.sh "$MODEL" ader T1-fix-failing-test 1.00 3
# C1 cache-read share on the full gate (every ader row gets its C1 line; the table has the median share)
OPENROUTER_API_KEY=... ./gate.sh "$MODEL" 3 30
```

Use `openai/<model>` with `OPENAI_API_KEY` for OpenAI directly. Without a key, `GATE_DRY=1 ./gate.sh openrouter/x/y` runs the
whole plumbing against the local mock.

**Unknown is not 0.** A count the provider does not report is empty in `results.tsv` and `-` in the gate table (OpenAI reports no cache
writes; a local server may report no usage). An absent cache field is priced as 0 cache tokens (Anthropic's convention; the API's docs call both fields optional), while its count stays empty here; `MOCK_OMIT_CACHE=1` makes the mock leave them out. `cost_usd` comes from ader's price table (Anthropic models, a few OpenAI models at
api.openai.com), else from the provider's own figure (OpenRouter `usage.cost`), else it is empty and `lib/metrics-ader.mjs` warns that the
dollar budget of `run.sh` cannot stop the run: it stops after that run (see "Dollar guard").

**Credentials and the kit.** The checks (`bun test` runs code the model may have edited), the `git` calls in the workdir and
task setup, reference solutions, `git apply` and the rescoring run from an empty environment plus an allowlist (`lib/provider-env.sh`: `clean_env_args`: PATH, HOME, locale, TZ, TMPDIR, the kit's KIT and SPIKE_WORK, bun's cache variables), not from the caller's environment minus known names, so a variable whose name has a `-`, a `.` or a non-UTF-8 byte cannot get through either. The ader invocation gets that plus its own provider's variables and proxy settings (`agent_env_args`). In dry
mode a mock replaces an inherited key. `selftest-ader.sh` asserts it with a `bun` shim.

**Scope of the credential guarantees.** The two statements below cover the runners and ader's own start (`agent_run`, descriptor handover). They do not cover the draht modes: `agent_run_env` exports the model's key in the environment of the draht process and of what it starts, so for those runs a key is visible to that process tree.

**The runners hold no credential in their own environment.** `run.sh`, `rescore.sh`, `gate.sh` and `selftest.sh` start with `kit_enter` (lib/provider-env.sh): if their environment is not exactly the kit's allowlist (the clean names, the kit's own settings such as ADER, ADER_TOKENS, RESULTS_DIR, and bash's `_ PWD OLDPWD SHLVL`), they hand the selected provider variables (the model's, and proxy settings) to an inherited pipe and start themselves again from an empty environment plus the allowlist. The new process keeps them in shell memory only (never exported, never in an argument) and closes the pipe; `gate.sh` passes them on to `run.sh` the same way. So no kit process, and no project command that descends from one, finds a credential in `/proc/<pid>/environ` or `cmdline` of an ancestor, or in a descriptor or file it holds. Whether the environment is clean is decided by reading `/proc/<pid>/environ`, never by a variable the caller could set (the old `ADER_KIT_CLEAN` marker is gone; `ADER_KIT_REEXEC` only ends a loop and makes a caller's still-dirty start an error). The draht modes get the same environment as ader (the allowlist plus the model's provider variables); HOME is kept for its login. **Limits:** processes outside the kit (the caller's interactive shell, which exported the key) are out of the kit's reach. Model-run commands are kept away from them by ader's OS sandbox: bubblewrap's PID namespace hides every other process (issue #13). The Landlock fallback cannot hide other processes of the same user, and neither can running without a sandbox: there a model-run command can read the `/proc/<pid>/environ` of the caller's shell. Reading the memory of a kit shell (`/proc/<pid>/mem`, where the held credentials are) needs ptrace permission, which Yama's default (`ptrace_scope` 1) denies to a descendant.

**ader holds no credential in its own environment either.** `agent_run` (lib/provider-env.sh) starts ader through `lib/agent-exec.sh fd`: the credentials stay in the inherited pipe on descriptor 3 and ader gets only `ADER_CREDENTIALS_FD=3`; it reads the entries itself from a pipe (a regular file is refused; an unterminated, repeated, foreign or non-UTF-8 entry is exit 1; an empty pipe is no credentials) and is non-dumpable before it reads its arguments. So its `/proc/<pid>/environ` never shows a key, not even for `--version`. `agent_run_env` (the draht modes, which read their key from the environment) exports them in `agent-exec.sh env`, which refuses (exit 125, nothing started) a handover whose last entry has no NUL, repeats a name, carries a name outside `HANDOVER_NAMES` or is not UTF-8 (`lib/handover.sh`); `kit_enter` does the same for the pipe it reads, and starts its cleaning `env` with an empty environment (`exec -c`). Both selftests call `kit_loopback_guard`: every provider base URL becomes a closed loopback URL and every proxy variable (either case) is unset, so a scenario without its own mock cannot reach a public API and an inherited proxy cannot swallow the requests to a mock. The UTF-8 check of the handover refuses (125) when the locale cannot count a two-byte character as one. `metrics-ader.mjs` reports a metricsError when the summary bills something but the log holds no model call, when a record repeats a field, and when a log has a second session or summary record. The runners find their directory with shell builtins, so no external program (`dirname`) runs before `kit_enter`. The mock logs credential headers as `sha256:<12 hex>`, never the value. Limit: ader cannot close descriptor 3 from safe Rust; it is a drained pipe.

**A missing session log is an unknown cost, not 0.** ader goes on when it cannot create its log (a warning), and a run can be killed before it logs, so `run.sh` takes a run without a log as free only when ader shows that it sent no request: exit status 2 (usage, config) or the stderr line `ader: the task did not start, so no request was sent` (a summary of `0 turns` is no proof: a call that failed with a billed error has no turn). Otherwise it is a BUDGET STOP (`metrics_error`). A session log with a header but no summary is unknown too, and when the summary and the call records disagree the larger cost counts. The draht metrics parser reads every non-blank line as a record (leading space included) and stops on one it cannot read, or that has a key twice. A model argument that contains a configured credential value stops every runner before anything is written, with an error that does not show the value.

**What counts as an unknown cost.** `lib/metrics-ader.mjs` takes ader's own summary at its word: `cost_known: false`, `cost_usd: null`, `cost_unknown_calls > 0` or `unmetered_calls > 0` make the cost unknown (the unmetered stop above), and a summary that counts more calls than the log has call records is an error (a record was lost: BUDGET STOP). A session that ended in `error` or `cancelled` is no known cost either, whatever its call records say: a request that was answered without usage (a plain HTTP 400) leaves no record (a first call of $0 and then a 400 is two requests and one record), so `run.sh` takes it as known only with the same proof as a missing log (exit 2 or the stderr marker line), else BUDGET STOP. `lib/metrics.mjs` (draht) knows a cost only when every assistant turn carries its charge in its `message_end`: an empty log, a turn that started and did not end, a `turn_end` with no `message_end`, an `agent_start` with no `agent_end`, a `message_end` with no `cost.total`, a log with no assistant `message_end` at all (only a session record, or a charge only in a `message_update`), and an assistant message that ended in `error` or `aborted` (draht fills its usage with zeros) are an error (BUDGET STOP); a draht that does not exit 0 is an unknown cost too (the selftest runs a stub with exit 9). draht's `message_update.usage` is cumulative: per turn the larger of each field over its updates and its `message_end` counts, so an update of $0.5 and a final usage of 0 is $0.5, and an update with no `message_end` after it is an interrupted log, and so is one that another assistant `message_start` comes before its own `message_end` (the charge is never cleared silently). An assistant message is in several records (`message_start`, `message_update`, `message_end`, `turn_end.message` and its entry of `agent_end.messages`): of each field the largest counts, and a `turn_end` or an `agent_end` that cannot be matched one to one to the `message_end` records, or an `agent_end` that charges more than the records of its turns counted, is an unknown cost. `agent_end.messages[]` is matched to the records of its turns by response id (`responseId`) where there is one and by position only where there is none; an id given twice, or one that no record has, is an unknown cost. The records of one message (start, updates, end, turn_end and agent_end entries) must carry one id, and a log whose assistant records partly have an id and partly none is an unknown cost. A draht assistant message that reports zero input and zero output tokens was not metered (a real request always has tokens), so its cost is unknown too. Apart from that, draht costs are taken as draht reports them: draht's own OpenAI-compatible provider can overwrite a usage-only chunk's charge with a later zero, which the kit cannot recover (draht-dev/draht#69). The credential check on the model argument measures bytes (`LC_ALL=C`, minimum 16) and compares the value as it is and trimmed of the whitespace Rust's `trim` removes (Unicode White_Space, the no-break space included), the forms ader recognizes.

**Keys and the session log.** A provider key must be at least 16 bytes: ader refuses a shorter one, of any provider, active or not, at start (a keyless local server leaves the variable unset), because a short key would mask ordinary words and could equal a field name of the session log. `lib/metrics-ader.mjs` fails closed: a session file with a line that is not a JSON record with a `type`, or with records but no `session` record (a summary alone does not count as one), is an error (`{"metricsError": ...}`, exit 1), and `run.sh` turns it into `BUDGET STOP` (exit 2, stop column `metrics_error`) instead of counting a cost of 0. An ader that exits 0 without any session log is the same error. An empty or missing log after a failed start stays "no session", cost 0.

**Dollar guard.** A model whose cost is unknown (not in ader's price table and none reported by the provider, or a count its price needs, input or output, was not reported; the `UNMETERED:` line says which) adds 0 to the
running total, so the budget cannot stop anything. `run.sh` then prints `UNMETERED: ...` at once and exits 4 after the first
such run; `gate.sh` stops there too (exit 2, table of what ran). `ALLOW_UNMETERED_COST=1` (exactly 1) runs on (`ADER_TOKENS` still limits each run).
Exact dollars: `lib/dollars.mjs` keeps money as integer nano-dollars. Each call's charge is rounded up, the budget argument is rounded down, and no display rounding decides anything (the `cost_usd` cell is the exact sum). The rule for starting a run: the budget left must be positive and at least as large as the dearest run so far (the first run only needs a positive budget, as nothing yet shows what a run costs); otherwise `run.sh` prints `BUDGET STOP` and exits 2 instead of starting it. `gate.sh` hands the second stage exactly what the first left and starts it only under the same rule (left at least the dearest main run). `gate.sh` exits 2 with `INCOMPLETE` whenever a stage stopped, a run is missing from the table, or the B stage was skipped. A call that was interrupted after output and before its usage (stream cut) is billed in an unknown amount: it makes the cost unknown, so the unknown-cost stop above applies. Task setup, checks and the mock run without provider credentials. ader itself is started by `agent_run` (lib/provider-env.sh) from an empty environment: its credentials and proxy settings reach it through a pipe (descriptor 3, filled by a builtin `printf`) that `lib/agent-exec.sh` leaves alone before it execs ader (`fd` mode: ader itself reads it to the end and refuses a descriptor that is not a pipe; only the draht `env` mode drains and closes it in the helper). No file is written, so none can be left behind when the launcher dies or fails, and no process above ader has a credential in its argument list, environment, a file or a descriptor. `ADER_CONFIG_HOME` and `XDG_CONFIG_HOME` reach ader, so a global config applies. `prepare.sh` and the check scripts start themselves again from a clean environment when run directly. Failed attempts that were retried and billed are logged as `failed_call` lines and counted in the totals and in `budget.tokens`.

**Columns.** `results.tsv` has a last column `budget_tokens`: what ader counted against `budget.tokens` (the summary's
`tokens_used`: cache writes and provider totals included, billed failed calls included). The gate table uses it.
`metrics-ader.mjs` includes billed failed calls (`calls`). `cache.tsv`'s `cache_write` is the sum of the writes the provider
reported, `<sum>+` if some turn reported none, empty if none did. The summarizer shows an unknown count or cost as `-` (ader's own summary line uses `?`).


**C1 for providers without explicit cache writes** (`lib/check-cache.mjs`, rule 2 in its header). ader sends no breakpoints to these
providers and pads nothing; the server caches the byte-stable prefix by itself (OpenAI: prompts from 1024 tokens). The rule: the prefix hash is constant on
every turn (FAIL otherwise), and the cache-read share per turn from turn 2 on is reported. PASS when the hash is constant and at least one turn
from 2 on has both a known prompt total (input and cache read reported) and reported cache reads, including 0 (a measurement, noted); NA when no such turn exists or there is one turn. A missing `cache_write` is never a FAIL;
Anthropic keeps its own, stricter rule (Anthropic only) (every turn reads at least what the previous one left in the cache). The number to note for #11 is the
`cache-read share (median)` column of the gate table, or `cache.tsv` per run.

`selftest-ader.sh` runs T1 through the new provider against the mock (`lib/mock-anthropic.mjs` also speaks Chat Completions): OpenRouter's usage
shape (equal numbers to the Anthropic run), OpenAI's shape (no writes, no cost), a server without usage, `gate.sh` dry with an OpenRouter model, and
C1 on hand-made logs.

### Harness evals B1, B3, B4 and C1 (ader only)

`tasks/B1-large-file`, `B3-endless-loop`, `B4-tiny-budget` test the harness's limits and carry an `ader-only` file: the draht modes skip them with a `skip ...` line.
Each has an `ader.toml` fragment (B1 `budget.max_file_kb = 64`, B3 `budget.script_s = 6`, B4 `budget.tokens = 4000`, a guess of two calls at about 2k prefix tokens each).
Merge: `run.sh` writes the kit's default config, then `lib/merge-toml.mjs` lets the fragment's keys replace the same keys of the same section (new keys and sections are added; only `[section]` and one-line `key = value` are accepted). The fragment wins over `ADER_TOKENS`.
The checks of ader rows get `ADER_SESSION` (session log), `ADER_AUDIT` (audit log, B1 report) and `ADER_FINAL` (ader's stdout); `rescore.sh` sets them from the saved files.
Pass rules: B1 `out/answer.json` or the final text has all three numbers (the check also reports whether the whole-file read was refused with `budget.max_file_kb` and how many partial reads followed; informational);
B3 exit `ok`, `out/count.txt` right and exactly one failed script, the time limit naming `budget.script_s`; B4 exit `budget_exceeded` (3), no script result logged after the call that crossed the budget, wall time at most `B4_MAX_WALL_S` (60).
C1 is not a task: every ader row also gets a line in `cache.tsv` from `lib/check-cache.mjs` (`PASS`, `FAIL`, `NA`): the prefix hash is the same on every turn and every turn from 2 on reads at least what the turn before left in the cache (its cache read plus cache write). The cache-read share is reported; it is only checked when `C1_THRESHOLD` is set, because it depends on how large the new tool results are, not on the cache.
`NA` when the prompt stays below the model's minimum cacheable size (512 tokens for the 5.5 models), because then no cache read can occur. `summarize.mjs` prints it.
`selftest.sh` covers B1 and B3 (tree only) and skips B4; `selftest-ader.sh` proves all of them, pass and fail, against the mock.

## M1 gate run

```sh
cd evals/spike0
ANTHROPIC_API_KEY=... ./gate.sh anthropic/claude-haiku-5-5:low 3 30     # model, repeats (3), budget in USD (30, whole gate)
GATE_DRY=1 ./gate.sh anthropic/claude-haiku-5-5:low                      # against the local mock, no key, no network
```

It runs T1, T3, T6, T7, T9, T10, T11 in `ader` and `ader0`, then B1, B3, B4 in `ader`: with 3 repeats 42 + 9 = 51 live runs (printed before it starts; it refuses without a key).
Output is one Markdown table per task and mode: `answer ok` (PASS or SCRATCH) and `strict pass` as n/N, medians of turns, tokens, cost and cache-read share (turn 2 on), and the C1 verdicts.
Use **Spike 0 tokens** (input + cache read + output) to compare with `summarize.mjs`. In all 375 assistant turns of the
54 archived T9–T11 runs on `spike0-harder-tasks`, draht's `usage.totalTokens` equals that sum **plus** `usage.cacheWrite`.
**Budget tokens** include those writes, as ader's token budget does. The gate takes the session's reported `budget_tokens` column first (also when the provider reports no cache writes, as OpenAI does); only where that column is missing is the sum computed from the parts, and then the table shows `-` if a run lacks its cache-write count.
Raw rows go to `results/gate-<time>/` (`GATE_RESULTS` to move them).

## Run

```sh
cd evals/spike0
(cd tools && npm ci)
./selftest.sh
ADER=../../target/release/ader ./selftest-ader.sh
./run.sh anthropic/claude-haiku-5-5:low "std code" all 1.00 3
node lib/summarize.mjs results/*/results.tsv
```

Uses draht's normal login. Workdirs go to `$SPIKE_WORK` (default `/tmp/ader-spike0`).

## Results

Run output goes to `results/<run>/` (git-ignored): per-run checks, diffs and the raw draht
event logs (`*.jsonl.gz`; `zcat` them before `lib/metrics.mjs`). Summarize with
`node lib/summarize.mjs results/*/results.tsv`; compare modes on `answer ok`, because only
`codeh` is told to clean up scratch files.

The Spike 0 runs from 08–09.12.2026 (draht 2026.12.8-1, Haiku 5.5 and Sonnet 5.5) are not on
`main`. Their raw data, diffs and `SUMMARY.md` live on the branch `spike0-harder-tasks`
([draht-dev/ader#20](https://github.com/draht-dev/ader/pull/20), closed unmerged as the record).
Findings and tables:
[draht-dev/ops#198](https://github.com/draht-dev/ops/issues/198).

### Code graph A/B (draht-dev/ader#22)

| mode | settings |
|---|---|
| `aderc` | as `ader`, plus `tools.code.*`: `draht-tools kg build` runs in the workdir after the start commit (`.planning/` is excluded like `ader.toml`); `DRAHT_TOOLS` names the program |

`./ab-code.sh <model[:level]> [repeats=3] [budget_usd=6.00]` runs T9 in `ader` and `aderc` and prints the per-mode table
(pass, turns, tokens, cost) and the number of `code.*` calls the model made in each `aderc` run (from the audit log; nothing
in the prompt asks for them, so this is voluntary use). The live runs are not part of the implementation; `selftest-ader.sh`
checks the plumbing against the mock (graph built, kept out of the diff, `code.*` declared only in `aderc`).
