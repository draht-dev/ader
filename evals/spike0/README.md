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
- `selftest-ader.sh` plumbing test of the ader modes against `lib/mock-anthropic.mjs` (see below).
- `lib/summarize.mjs` aggregates `results.tsv` files to Markdown.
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
`ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_BASE_URL`, `ADER_TOKENS` (budget.tokens, default 2000000; it counts cache reads),
`ADER_EXEC_WANT` (allow.exec candidates, default `bun git grep rg`, dropped if not on PATH), `RESULTS_DIR`, `SPIKE_WORK`.

`./selftest-ader.sh` starts a local mock of the Messages API, runs `run.sh` in mode `ader` for T1 and checks: row is PASS, 2 turns,
the token and cost columns equal the numbers the mock sent, the session copy exists, key and endpoint reach the mock, the exec list and
effort arrive, `ader.toml` is not in the diff; and a no-op script gives FAIL with `ader0` (hint off). It proves the plumbing.
It proves nothing about model behaviour, real token counts, prices of other models, or tasks other than T1 (the checks of all tasks are covered by `selftest.sh`).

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
