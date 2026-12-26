# ader

ader is a command-line coding agent written in Rust. Give it a task and a project
directory. The model gets one tool, **`codemode`**, and writes JavaScript that runs
in QuickJS. A script can read several files, compare them and return just the
relevant lines in one turn. Rust checks each file operation and command against
your `ader.toml` rules.

**No telemetry.** ader itself sends only model requests, and requests to the
[MCP servers](docs/mcp.md) you configure. Model requests can contain your prompt,
source code and command output. Choose a provider you trust with that data.

## Quickstart from source

Use a recent stable Rust toolchain with Cargo, a C compiler and Git. QuickJS and
ring include C code. With Nix and flakes enabled, `nix develop` in the checkout
provides the build tools.

```sh
git clone https://github.com/draht-dev/ader.git
cd ader
cargo build --release --locked -p ader
./target/release/ader --version
./target/release/ader --help
```

These checks work without an API key. To try a task, set `ANTHROPIC_API_KEY` in
your environment and `MODEL_ID` to an Anthropic model ID your account can use.
The example uses a temporary project containing one document and gives the model
read access to that file only.

```sh
demo=$(mktemp -d)
cp README.md "$demo/"
cat > "$demo/ader.toml" <<'EOF'
[allow]
read = ["README.md"]
write = []
exec = []
EOF
./target/release/ader -C "$demo" --model "anthropic/${MODEL_ID:?Set MODEL_ID first}" \
  -p "Read README.md and explain how to run a task from stdin."
```

For another provider, use the matching `--model` and environment variables below.
Model calls may incur charges.

## Install

From the checkout, install into Cargo's bin directory (usually `~/.cargo/bin`).

```sh
cargo install --locked --path crates/cli
ader --version
```

On Linux, `nix build .#ader-static` also builds a static musl binary at
`result/bin/ader` for the host architecture (x86_64 or arm64).

The macOS release binary requires Apple silicon and macOS 11.0 or later.

Use the source instructions until a [release](https://github.com/draht-dev/ader/releases)
exists for your platform. For a published tag, set `TAG` to its full name, including
the leading `v`. From the checkout, use the GitHub CLI to download the assets.
Authenticate `gh` first if the repository requires it.

```sh
download=$(mktemp -d)
gh release download "${TAG:?Set TAG first}" -R draht-dev/ader \
  -p 'ader-*.tar.gz' -p SHA256SUMS -D "$download" &&
  ADER_RELEASE_BASE_URL="file://$download" sh install.sh "$TAG"
```

The installer verifies SHA-256 and runs the binary's `--version` before replacing
`~/.local/bin/ader`. Set `ADER_INSTALL_DIR` to change the destination. Put that
directory on your `PATH`. To read the guides offline, unpack the archive and
open its `README.md`. See [releases](docs/release.md) for targets and prerequisites.

### Running commands on Linux

Install **bubblewrap** with your distribution's package manager if you want
ader to run builds or tests. Use a current version. ader needs `--overlay` and
`--overlay-src`, added in [0.11.0](https://github.com/containers/bubblewrap/releases/tag/v0.11.0).
It also needs unprivileged user namespaces and overlayfs. Setuid builds are refused.

ader checks [fixed locations](docs/sandbox.md#where-bubblewrap-comes-from) for
`bwrap` and ignores `PATH`. For another location, set `bwrap_path` under
`[sandbox]` in your **global** `~/.config/ader/ader.toml` to the absolute path
of the executable.

If bubblewrap is missing or unusable, the default `auto` setting tries Landlock.
Under Landlock a program cannot create, rename or remove entries directly in the
project root. A build that creates `dist/` there can fail. If neither sandbox
can enforce your rules, ader refuses to run the command.

Programs do not see your home directory, so `cargo` does not find its downloaded
packages and `npx` from nvm does not start. List the toolchains and package
caches they may read in the global file. [The sandbox guide](docs/sandbox.md#toolchains-and-package-caches-in-the-home-directory)
has lines to copy for Rust, Node, Go and Python.

## Providers

Select a model with `--model provider/id` or `model.use`. The default is
`anthropic/claude-haiku-5-5`. Set credentials and endpoints outside the project,
in the environment. Every configured provider key must be at least 16 bytes
and cannot be all or part of a [reserved protocol word](docs/protocol-words.md).
Unset unused credentials. See [credential handling](docs/security.md#credentials-and-redaction)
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
See [roles, fallback and the cost log](docs/router.md).

## Modes

| Command | Input and output |
| --- | --- |
| `ader -p "Explain this project"` | One task in `--mode text` (the default). Prints the final answer on stdout. Use `-p -` to read the task from stdin. |
| `ader --mode json -p "Explain this project"` | One task. Streams JSON Lines events on stdout, including the final answer. |
| `ader --mode rpc` | Reads JSON Lines commands on stdin and returns responses and events on stdout. Runs one independent task at a time. |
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
writes. Commands are disabled. **A project can change defaults**, including the
command list and sandbox backend. Before running in an unfamiliar checkout, review
its `ader.toml` and set your own limits in the global file (usually
`~/.config/ader/ader.toml`). A project cannot relax explicit global restrictions.

- [Configuration reference](docs/reference.md) covers every key, default and example.
- [Configuration layering](docs/config.md) explains how the two files combine.
- [Budgets and deny patterns](docs/budgets.md) limit the bytes read and written, the
  programs started and the time of a task, and refuse paths and commands by pattern.
  Exit code 3 means that the token or time budget is used up.
- [Network access](docs/network.md): with the sandbox on, scripts and the programs they
  run have no network by default. `[allow] net` in the global file lists the hosts that
  `tools.net.fetch` and, through a local proxy, programs may reach.
- [Security model](docs/security.md) explains what the model can see, where data
  stays on disk and how to restrict access.
- [Linux sandbox](docs/sandbox.md) covers bubblewrap, Landlock and seccomp. On macOS
  the default sandbox refuses commands. File tools still work.

**You commit the changes.** ader leaves edits in the working tree. Even when
you allow `git`, the sandbox makes all of `.git/` read-only. Git can show
history and differences, but cannot stage, commit or merge. Scripts also cannot
change Git hooks or included Git configuration files.

## Inside codemode

The built-in host functions are `tools.fs.read`, `tools.fs.list`, `tools.fs.write`,
`tools.fs.rename`, `tools.fs.remove` and `tools.exec`. `tools.net.fetch` exists when
`allow.net` lists a host. In a project with a code graph from `draht-tools kg build`,
`tools.code.exports`, `tools.code.references` and `tools.code.importers` answer which
exports nothing uses, where a symbol is used and which files import a file
([code graph](docs/code.md)). MCP servers from `[mcp.<name>]` in `ader.toml` (stdio or
Streamable HTTP) are available as `tools.<name>.<tool>(...)`
([MCP servers](docs/mcp.md)). Scripts can call `api()` to list
names, `await api("fs.read", "exec")` for signatures or
`await api({ query: "list files" })` to search. Looking up a function grants no
permissions. The tool declarations and system prompt stay stable during a task so
providers can reuse their cached prefix.
The [tool guide](docs/tools.md) covers discovery, result limits, temporary
output files and the contract for tool providers.

## Development

Run `cargo test --workspace` for the Rust suite and `scripts/test-install.sh` for the
offline installer tests (Python 3, curl, tar, gzip and a SHA-256 tool). The
[eval suite](https://github.com/draht-dev/ader/tree/main/evals/spike0) runs 13 coding tasks, four harness checks, cache
measurements and benchmarks for startup and idle memory. It can compare two
variants and says whether a difference is larger than chance.

[MIT license](LICENSE)
