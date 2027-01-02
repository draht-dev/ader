# ader

ader is a command-line coding agent. Give it a project and a task. The model
writes JavaScript to read files, make edits and run commands under your rules.

## Install

Install [ader](https://ader.draht.dev) **v0.1.0-alpha.3** on Linux (x86-64 or ARM64)
or macOS (Apple silicon). The [installer](https://ader.draht.dev/install.sh)
checks the archive's SHA-256 checksum and installs the executable in
`~/.local/bin` without sudo.

```sh
curl -fsSL https://ader.draht.dev/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
ader --version
```

To pin this version, add `-s -- v0.1.0-alpha.3` after `sh`.
For a manual installation, follow the steps below.

### Install from downloaded files

Download your [release](https://github.com/draht-dev/ader/releases) archive,
`SHA256SUMS` and `install.sh` into a directory with no spaces in its path.
Run these commands there to verify and install the binary.

```sh
export PATH="$HOME/.local/bin:$PATH"
ADER_RELEASE_BASE_URL="file://$PWD" sh install.sh
ader --version
```

Already unpacked a verified archive? Copy `ader` to a directory on your `PATH`.
Keep `README.md` beside `docs/` for offline reading. If there is no
[build for your system](docs/release.md), [build from source](#build-from-source).

## Quickstart

Set `ANTHROPIC_API_KEY` in your environment for the default model, or
[choose another provider](#providers). Model calls may incur charges.
Try a task in a temporary project.

```sh
demo=$(mktemp -d)
printf '%s\n' 'We release on Fridays.' > "$demo/notes.txt"
ader -C "$demo" -p "Read notes.txt. When do we release?"
```

**No telemetry.** ader itself sends only model requests and requests to
[MCP servers](docs/mcp.md) you configure. Model requests can include your
prompt, code and command output. Choose a provider you trust with that data.

## Build from source

From a [source checkout](https://github.com/draht-dev/ader), use recent stable
Rust, Cargo and a C compiler. Put Cargo's bin directory (usually `~/.cargo/bin`)
on your `PATH`.

```sh
cargo install --locked --path crates/cli
ader --version
```

With Nix and flakes, `nix develop` provides the build tools.
See [local verification](docs/release.md#local-verification) for a static Linux build.

## Providers

Run `ader --pick-model` to choose a model on startup, or type `/model` during a
[terminal session](docs/repl.md#choosing-a-model). Each model keeps its own conversation.

Select a model with `--model provider/id` or `model.use`. The default is
`anthropic/claude-haiku-5-5`, the cheapest of the [Claude models](docs/providers.md#claude-models).
Set credentials and endpoints outside the project, in the environment. Every
configured provider key must be at least 16 bytes and cannot be all or part of a
[reserved protocol word](docs/protocol-words.md). Unset unused credentials. See [credential handling](docs/security.md#credentials-and-redaction)
for redaction limits and the Linux pipe option.

| Model | Credential | Base URL variable and default |
| --- | --- | --- |
| `anthropic/<model>` | `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN` (API key wins) | `ANTHROPIC_BASE_URL` · `https://api.anthropic.com` |
| `openai/<model>` | `OPENAI_API_KEY` (optional with a custom base URL) | `OPENAI_BASE_URL` · `https://api.openai.com/v1` |
| `openrouter/<vendor>/<model>` | `OPENROUTER_API_KEY` | `OPENROUTER_BASE_URL` · `https://openrouter.ai/api/v1` |
| `openai-compat/<model>` | `OPENAI_COMPAT_API_KEY` (optional) | `OPENAI_COMPAT_BASE_URL` (required) |

For a local Chat Completions server, use `openai-compat`. It never uses
`OPENAI_API_KEY`. If you use a proxy, add the local host to
[`NO_PROXY`](docs/providers.md#proxies). The server should support streaming,
tool calls and usage reporting. Without usable token counts ader stops further work.

```sh
OPENAI_COMPAT_BASE_URL=http://127.0.0.1:8080/v1 \
  ader --model "openai-compat/${MODEL_ID:?Set MODEL_ID first}" -p "Summarize this project."
```

See [provider behavior](docs/providers.md) for request formats, caching, usage,
costs and the checks before tool calls run.

`model.use` and `--model` also take a role such as `implement`: a chain of models
from `.draht/router.json`. If the first gives no answer, the next one takes over.
By default, ader logs each request's cost in `.ader/costs.jsonl`, with or without a role.
See [roles, fallback and the cost log](docs/router.md). `ader --cache-report` shows what the
[prompt cache](docs/cache.md) read, missed and saved.

## Modes

| Command | Input and output |
| --- | --- |
| `ader -p "Explain this project"` | One task in `--mode text` (the default). Prints the final answer on stdout. Use `-p -` to read the task from stdin. |
| `ader --mode json -p "Explain this project"` | One task. Streams JSON Lines events on stdout, including the final answer. |
| `ader --mode rpc` | Reads JSON Lines commands on stdin and returns responses and events on stdout. Runs one task at a time; the prompts share one conversation. |
| `ader` | On a terminal: a line mode. The prompts share one conversation, and Ctrl+C stops only the running task. See [line mode](docs/repl.md). |

Progress and diagnostics go to stderr. Use `-C <dir>` to choose a project,
`--effort` for reasoning effort and `--no-session` to skip both the conversation
and cost logs. The [tool audit log](docs/security.md#local-files) is separate.
See the [event and RPC reference](docs/events.md) for schemas and exit codes.

`AGENTS.md` in the project root and the project's skills (`.agents/skills`,
`.draht/skills`) are part of the prompt in every mode. See
[AGENTS.md and skills](docs/repl.md#agentsmd).

## Permissions and configuration

With no configuration, tools can read and write the project, except for protected
writes and [`.env` files](docs/budgets.md#env-files). Commands are disabled. A project can ask for
commands in its `ader.toml`. **Nothing runs until you allow it** with `ader trust`, which
shows what the project asks for and [remembers your answer](docs/config.md#settings-for-one-project)
for all its branches and worktrees. Your own limits go into the global file (usually
`~/.config/ader/ader.toml`). A project cannot relax them.

- [Example workspaces](https://github.com/draht-dev/ader/tree/main/examples) are small projects with settings and a task to try.
- [Configuration reference](docs/reference.md) covers every key, default and example.
- [Configuration layering](docs/config.md) explains how the two files combine.
- [Budgets and deny patterns](docs/budgets.md) limit the bytes read and written, the
  programs started and the time of a task, and refuse paths and commands by pattern.
  Exit code 3 means that the token or time budget is used up.
- [Security model](docs/security.md) explains what the model can see, where data
  stays on disk and how to restrict access.
- [Linux sandbox](docs/sandbox.md) covers bubblewrap, Landlock and seccomp. On macOS
  the default sandbox refuses commands. File tools still work.

**You commit the changes**, unless you [let ader do it](docs/sandbox.md#commits-by-programs)
with `git = "commit"` under `[sandbox]` in your global file. ader leaves edits in the working
tree. You can keep editing while a task runs. ader's own file tools do not overwrite a
[file that changed](docs/tools.md#file-changes) since the model last read it. With bubblewrap
the changes of a command arrive when it ends. If
[you changed the same files meanwhile](docs/sandbox.md#bwrap-staging), none of them is
applied. With Landlock a command writes to the files directly, so a formatter can overwrite
an edit.

When you allow `git`, start ader at the repository root for history and diffs.
In a [subfolder or linked worktree](docs/sandbox.md#git-in-subfolders-and-linked-worktrees)
you may need to grant access to the main repository's `.git` directory.
That exposes the whole history to sandboxed programs. By default they cannot stage,
commit or merge, because `.git` is read-only. Git hooks and included Git configuration
files are always protected from changes.

### Running commands on Linux

**Programs have no network by default.** With bubblewrap, tests that start a server
on `localhost` work all the same. With Landlock [they fail](docs/sandbox.md#tests-that-start-a-local-server).
Run `npm install`, `cargo fetch` or `pip install` outside ader, or use bubblewrap and
list trusted hosts in [`allow.net`](docs/network.md#allownet) in your global file.
Scripts can also reach these hosts through `tools.net.fetch`. Programs get a private home
directory. See [toolchains and caches](docs/sandbox.md#toolchains-and-package-caches-in-the-home-directory)
to share installed packages or let Cargo download new ones.

Install **bubblewrap** with your distribution's package manager. Use a current
version with the overlay options added in [0.11.0](https://github.com/containers/bubblewrap/releases/tag/v0.11.0).
It needs unprivileged user namespaces and overlayfs. Setuid builds are refused.

ader checks [fixed locations](docs/sandbox.md#where-bubblewrap-comes-from) for `bwrap`
and ignores `PATH`. If it misses yours, set or correct `bwrap_path` under `[sandbox]`
in your [global file](docs/config.md) with the absolute path to the executable.

If bubblewrap is unavailable, or most of the project
[belongs to another group](docs/sandbox.md#files-of-another-group), `auto` tries Landlock.
Programs then cannot create, rename or remove entries directly in the project root.
If neither sandbox can enforce your rules, ader refuses the command.

## Inside codemode

The model gets one tool, `codemode`. Its scripts run in QuickJS. Rust checks
each file operation and command against `ader.toml`. Scripts can call `api()`
to list functions and `await api("fs.read", "exec")` for their signatures.
See the [tool guide](docs/tools.md) for the full list, including
[network access](docs/network.md) and [code graph queries](docs/code.md).
[MCP servers](docs/mcp.md) add functions under their own names.

## Development

Run `cargo test --workspace` for the Rust suite and `scripts/test-install.sh` for the
offline installer tests (Python 3, curl, tar, gzip and a SHA-256 tool). The
[eval suite](https://github.com/draht-dev/ader/tree/main/evals/spike0) runs 13 coding tasks, four harness checks, cache
measurements and benchmarks for startup and idle memory. It can compare two
variants and says whether a difference is larger than chance.

[MIT license](LICENSE)
