# `ader.toml` reference

All settings are optional. A file must be regular UTF-8 text up to 1 MiB. Symlinks,
unknown keys and invalid values are rejected. To limit every project, use the global
file. To set preferences for just one project, use `ader.toml` in its root (the current
directory or `-C`). What you allow just one project goes into a
[`[project."<path>"]` section](config.md#settings-for-one-project) of the global file, which takes the keys below except `mcp`.

ader looks for the global file in the first applicable location.

1. `$ADER_CONFIG_HOME/ader.toml` when set. The directory must be absolute.
2. `$XDG_CONFIG_HOME/ader/ader.toml` when the directory is absolute.
3. `$HOME/.config/ader/ader.toml`.

A project may narrow an explicit global rule. For example, a global `allow.write = []`
prevents projects from granting write access. **Defaults do not constrain projects.**
A project may pick a different model, effort or prompt hint. The flags `--model` and
`--effort` take precedence. See [configuration layering](config.md) for merge rules.

## Example

This configuration allows reading source files and the README, with no tool writes
or commands. ader can still write its own [local logs](security.md#local-files).

```toml
[allow]
read = ["src", "README.md"]
write = []
exec = []

[budget]
tokens = 50000
script_s = 30

[sandbox]
backend = "auto"
```

Each table below gives an example **value**. Use the short key inside its section,
as above, or assign the full dotted key at the top level. For an unset default, omit
the key. The `_kb` limits use KiB (1,024 bytes), the `_mb` limits MiB (1,048,576 bytes).

## Model

| Key | Type | Default | Example | Meaning |
| --- | --- | --- | --- | --- |
| `model.use` | string | `"anthropic/claude-haiku-5-5"` | `"openai/gpt-4o"` | Provider and model ID separated by a slash, without whitespace. See [providers](../README.md#providers) for keys and endpoints. |
| `model.effort` | string | unset | `"high"` | Requested reasoning effort. One of `low`, `medium`, `high`, `xhigh`, `max`. Omit for the provider default. |
| `model.max_tokens` | integer | `32000` | `4096` | Maximum output tokens requested per model response, from 1 to 4,294,967,295. Thinking counts too. Provider and model limits still apply. |
| `model.cache_ttl` | string | `"5m"` | `"1h"` | How long Anthropic keeps the cached prompt after its last use, `5m` or `1h`. An hour pays off when you pause for 5 to 60 minutes between prompts, and costs more otherwise. See [the prompt cache](cache.md). Other providers ignore it. |

Anthropic receives the requested effort. For OpenAI reasoning models that support
the setting, `xhigh` and `max` map to `high`. OpenRouter maps `max` to `xhigh`.
`openai-compat` omits effort.

## Allowlists

| Key | Type | Default | Example | Meaning |
| --- | --- | --- | --- | --- |
| `allow.read` | array of strings | `["."]` | `["src", "README.md"]` | Files and directory trees that tools may read or list. |
| `allow.write` | array of strings | `["."]` | `["src", "tests"]` | Files and directory trees tools may create, change, move or remove. Protected paths remain off limits. |
| `allow.exec` | array of strings | `[]` | `["git", "rg"]` | Bare program names that `tools.exec` may start, without arguments. An empty list disables it. A project cannot allow programs by itself, see [`ader trust`](config.md#settings-for-one-project). In the sandbox all of `.git/` is read-only by default. Git can show history and differences [when it can find the repository](sandbox.md#git-in-subfolders-and-linked-worktrees), but cannot stage, commit or merge. You commit the edits from the working tree, or let programs do it with `sandbox.git`. |
| `allow.net` | array of strings | `[]` | `["docs.rs", "*.crates.io"]` | Hosts that `tools.net.fetch` and, through ader's proxy, programs may reach, on ports 443 and 80 or on the one named (`docs.rs:8443`). A project cannot open the network without the global file. See [network access](network.md). |
| `allow.env_files` | boolean | `false` | `true` | Whether `.env` files are like other files. By default scripts and sandboxed programs cannot read or change them. Only the global file can set `true`. See [`.env` files](budgets.md#env-files). |

Paths are relative to the project root. `.` covers the project. Entries name paths,
without glob expansion. Absolute paths, parent components (`..`), backslashes, NUL
and blank entries are invalid. A symlink named as a root grants its resolved target,
which can be outside the project. Check the targets before granting access.
Program names may contain neither white space nor path separators nor `..` nor NUL. See the
[security model](security.md) for protected paths, exceptions and subprocess access.

## Budgets

| Key | Type | Default | Example | Meaning |
| --- | --- | --- | --- | --- |
| `budget.max_file_kb` | integer | `1024` | `512` | Size limit per file read or write, 1–1,048,576 KiB. Scripts can read larger files in parts. |
| `budget.script_s` | integer | `60` | `30` | Time limit per script including host calls, 1–3,600 seconds. A shorter command timeout still applies. |
| `budget.tokens` | integer | `200000` | `50000` | Positive token budget across model calls in one task, including input and output. Unknown usage stops further work. |
| `budget.read_mb` | integer | `50` | `10` | Bytes that `fs.read` may read in one task, 1–1,048,576 MiB. Listings do not count. |
| `budget.write_mb` | integer | `10` | `2` | Bytes that `fs.write` may write in one task, 1–1,048,576 MiB. What programs write does not count. |
| `budget.exec_max` | integer | `200` | `20` | Programs that `tools.exec` may start in one task, 1–1,000,000. Every start of an MCP server that is a program counts too. |
| `budget.task_min` | integer | unset | `30` | Time limit of a task in whole minutes, 1–10,080, model requests and scripts together. Unset means no limit. |
| `budget.declaration_tokens` | integer | `2000` | `0` | Nonnegative estimate for tool signatures in the prompt, at four characters per token. Zero keeps just the index and runtime types. |

The declaration estimate excludes the index and runtime types. It changes what the
model sees up front. It does not change permissions. A project may lower this limit
and the other budgets. The token budget uses reported usage after each call, so the
last call can take the total over the limit. [Budgets and deny patterns](budgets.md)
describes what each budget counts and what happens at its limit.

## Hooks

| Key | Type | Default | Example | Meaning |
| --- | --- | --- | --- | --- |
| `hooks.log` | boolean | `true` | `false` | Append host calls to `.ader/audit.jsonl`. Session logging is controlled separately by `--no-session`. |
| `hooks.truncate_kb` | integer | `256` | `64` | Inline limit for eligible result fields such as command stdout and stderr, 1–65,536 KiB. Longer output can spill to `.ader/tmp/` within the task's disk allowance. |
| `hooks.deny` | array of strings | `[]` | `["**/*.pem", "git push*"]` | Path and command patterns that are refused even where `allow` covers them. Denied paths are also [hidden from programs](budgets.md#what-programs-see) in the sandbox. A project can only add patterns. See [deny patterns](budgets.md#deny-patterns). |
| `hooks.hint` | boolean | `true` | `false` | Include usage tips for codemode in the tool description. |

## Code graph

| Key | Type | Default | Example | Meaning |
| --- | --- | --- | --- | --- |
| `code.graph` | string | `".planning/codebase/graph.json"` | `"build/graph.json"` | Graph file that `draht-tools kg build` wrote, relative to the project and inside `allow.read`. `tools.code.*` exists only when it does. See [code graph](code.md). |

## MCP servers

| Key | Type | Default | Example | Meaning |
| --- | --- | --- | --- | --- |
| `mcp.project_env` | array of strings | `[]` | `["DOCS_TOKEN"]` | Global file only. Environment variables that servers defined in a project may refer to. |
| `mcp.project_hosts` | array of strings | `[]` | `["docs.example", "127.0.0.1:8080"]` | Global file only. Hosts that the `url` of a server defined in a project may name. |

A server is a table `[mcp.<name>]` with these keys. [MCP servers](mcp.md) has examples and the rules for
secrets and for servers that a project defines.

| Key | Type | Meaning |
| --- | --- | --- |
| `command` | array of strings | Program and arguments of a server that is a program. In a project file the program must be in `allow.exec`. |
| `env` | table of strings | Variables for that program. `$NAME` refers to an environment variable of ader. |
| `url` | string | Address of a server that speaks Streamable HTTP. A server has either `url` or `command`. |
| `headers` | table of strings | Headers of every request to that address, with references as in `env`. |
| `enabled` | boolean | `false` switches the server off. The default is `true`. |
| `sandbox` | boolean | Global file only, with `command`. `false` runs the program [outside the sandbox](mcp.md#outside-the-sandbox), with your rights. The default is `true`. |

## Sandbox

| Key | Type | Default | Example | Meaning |
| --- | --- | --- | --- | --- |
| `sandbox.backend` | string | `"auto"` | `"bwrap"` | How to confine programs. `auto` tries bubblewrap then Landlock, and says why when it takes Landlock. `bwrap` or `landlock` requires that backend. `off` runs programs unconfined. A project cannot choose `off` by itself. |
| `sandbox.git` | string | `"read"` | `"commit"` | What programs may do with the project's Git repository. `read` lets them look at it. `commit` lets them also commit and create or switch branches, with bubblewrap. A project can only go back to `read`. See [commits by programs](sandbox.md#commits-by-programs). |
| `sandbox.bwrap_path` | string | unset | `"/usr/bin/bwrap"` | Global file only. Absolute path of the only bubblewrap executable to consider. By default ader checks fixed system locations and an optional build-time path. |
| `sandbox.read` | array of paths | `[]` | `["~/.cargo/registry"]` | Global file only. Absolute or `~/` paths of directories and files that programs may also read and execute. An entry that does not exist is skipped. File tools do not see them. See [toolchains and package caches](sandbox.md#toolchains-and-package-caches-in-the-home-directory). |
| `sandbox.env` | table of strings | `{}` | `{ CARGO_HOME = "~/.cargo" }` | Global file only. Fixed environment variables for programs, also with `backend = "off"`. A leading `~/` in a value is the home directory. Names of credentials and the variables the sandbox sets itself are refused. The values are not masked in logs and requests to the model, so they must not be secrets. Programs in a sandbox without a network also get `npm_config_fetch_retries=0` and `pnpm_config_fetch_retries=0`, so that npm and pnpm give up at once; an entry here or in the `env` of an MCP server wins. |

An enforcing backend refuses `exec` if it cannot isolate the program. OS confinement
is available only on Linux. See [sandbox requirements and limits](sandbox.md) before
enabling commands.
