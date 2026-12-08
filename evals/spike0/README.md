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
- `lib/metrics.mjs` turns, tokens, cost and tool calls from draht's JSON events.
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

## Run

```sh
cd evals/spike0
(cd tools && npm ci)
./selftest.sh
./run.sh anthropic/claude-haiku-5-5:low "std code" all 1.00 3
node lib/summarize.mjs results/*/results.tsv
```

Uses draht's normal login. Workdirs go to `$SPIKE_WORK` (default `/tmp/ader-spike0`).

## Results

`results/SUMMARY.md` aggregates all runs (re-scored: only `codeh` is told to clean up scratch files, so compare modes on `answer ok`); `results/<run>/` holds per-run checks, diffs
and the raw draht event logs (`*.jsonl.gz`; `zcat` them before `lib/metrics.mjs`).
`results/smoke/` are the two pipeline smoke runs, the first one without the
codemode permission rule. They are not part of the summary.
