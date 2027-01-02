# Security model

Treat the model, repository contents and command output as untrusted. A file can
contain instructions that persuade the model to read another file, edit code or run
a build. **Only grant access to data you are willing to send to your provider.**
Review changes before running them outside ader.

## Before opening an unfamiliar project

Without configuration, tools can read and write the project except for
[`.env` files](budgets.md#env-files), and cannot run programs or use the network. A project cannot change that by
itself: programs, hosts, `.env` files, commits and `sandbox.backend = "off"` need an entry in your global file, which
[`ader trust`](config.md#settings-for-one-project) writes after showing you what the project asks for. It
can define [MCP servers](mcp.md#servers-of-a-project-file), but they get no variable and
no connection that your global file does not permit.
An entry holds for every branch, and allowed programs run what the branch contains, in the sandbox.
Read the project's `ader.toml` first. Its `AGENTS.md` and skills become part of the
prompt: they [cannot change a setting](repl.md#what-project-text-can-do), but they can
tell the model what to do. Put restrictions you need to keep in your
[global file](config.md), outside the checkout. For example, to allow inspection of
a project while blocking tool writes and commands, set these global rules.

```toml
[allow]
read = ["."]
write = []
exec = []

[sandbox]
backend = "auto"

[hooks]
log = true
```

Narrow `read` further if the project contains private files. Check where symlinks
lead. If a project tries to widen a global rule, ader reports both settings and exits
before a model call. A project can choose a different provider and model, also through
the roles in its [`.draht/router.json`](router.md#drahtrouterjson). Use
`--model provider/id` to pin the destination and check your environment's base URLs
and proxies. The [reference](reference.md) lists the available settings.

## Script boundary

The model can call one tool, `codemode`. Its JavaScript runs in an embedded QuickJS
runtime without direct access to files, processes, the environment or network.
It can use only the host functions exposed to that task. `api()` describes those
functions. It cannot grant permissions.

Each script has a 256 MiB JavaScript memory limit, a deadline (`budget.script_s`,
60 seconds by default) and a 40 KiB inline output limit. The engine can run four
host calls concurrently. Calls must cooperate with cancellation and deadlines.
These limits do not bound the memory or CPU of the whole process or its children.
QuickJS runs inside ader, so a bug in the engine or host is outside this boundary.

## Tool boundary

Rust checks what each script asks to do. A policy violation identifies the rule
that refused the call. Earlier writes can persist even if a later call fails.

- `allow.read` controls `fs.read` and `fs.list`. A recursive listing skips ignored
  paths, but a script can still read an ignored file by name if its path is allowed.
- `allow.write` controls `fs.write`, `fs.remove` and both sides of `fs.rename`.
  Scripts cannot overwrite the project root, `.ader`, `ader.toml`, Git metadata,
  hooks and included Git configuration, or the global config directory and its
  lookup path. Write protection does **not** make a file private.
- Allowlist roots and accessed paths are resolved through symlinks. A root that
  names a link can grant access outside the checkout. When both layers set paths,
  the project must fit the global roots by name and after resolution. Removing or
  renaming a symlink acts on the link.
- `hooks.deny` refuses paths and commands by pattern even where these lists allow them.
  Programs in the sandbox cannot read or change them either. `.env` files are denied by default.
  See [deny patterns](budgets.md#deny-patterns) for what this does not cover.
- `allow.net` lists the hosts that `net.fetch` and, through ader's proxy, programs may
  reach. Without an entry there is no `net.fetch`. A listed host is trusted with
  whatever a script sends to it. See [network access](network.md).
- `[mcp.<name>]` adds the tools of an [MCP server](mcp.md). A server behind a `url` is
  trusted with whatever a script sends to it, and `allow.net` does not apply to it. One
  that is a program runs in the sandbox like a program of `exec`, without a network. If your
  global file defines it, it needs no entry in `allow.exec`. With `sandbox = false` there, it
  runs [outside the sandbox](mcp.md#outside-the-sandbox) with your account's access. A project
  cannot set that.
- `allow.exec` names programs that `tools.exec` may start directly. The host resolves
  bare names on a search path excluding empty, relative and project entries. It
  passes arguments directly, without a shell. An allowed interpreter, build tool
  or Git command can itself run other code. The name check alone cannot contain it.

## Programs on Linux

With `auto`, ader probes bubblewrap first, then native Landlock (ABI 3 or newer).
Both use seccomp. If neither can enforce isolation, the command is refused. Pin
`bwrap` or `landlock` to require one. Only the global file may name a bubblewrap
binary. On systems without a backend, including macOS, the file tools still work.

Confined programs get a cleaned environment, private home and temporary space.
They can read the allowed paths and the system files, libraries and search-path
directories needed to run programs. They can write to allowed paths subject to
protection, scratch space and certain devices. Confined programs cannot use the
network, except through ader's proxy to the hosts in `allow.net`, which needs bubblewrap.
Under bubblewrap a program can also connect to
[servers it started itself](sandbox.md#tests-that-start-a-local-server), which nobody else can
reach. This does not block ader's own model requests.

`.git` is read-only for confined programs. With [`git = "commit"`](sandbox.md#commits-by-programs) in your global
file, ader checks what a program did to the repository and takes over commits, new branches, new tags and staged
files. Git settings, hooks and remotes stay as they are. Hooks run only inside the sandbox. ader does not judge what is
in a commit: read it before you push it or run what it changed.

**`off` runs commands with your user account's access.** ader warns when such a
task can run programs, through `exec` or as [MCP servers](mcp.md). It still filters
private environment variables. A program
can otherwise access your files, credentials, processes and network directly.
Do not enable it for untrusted code. If only one MCP server needs it, take
[that server](mcp.md#outside-the-sandbox) out of the sandbox and leave it on for the rest.

### Important limits

- **Bubblewrap** stages writes in an overlay until the command ends. ader checks
  the changes before applying them. Other processes cannot see the staged edits
  in the project during the call. It cannot change
  [files of another group](sandbox.md#files-of-another-group). A rejected batch is discarded. Staging needs
  disk space, existing directory roots and read access to them. A failed cleanup
  after a successful apply can leave originals behind. Check the reported path
  before removing anything.
- **Landlock** changes live files. It cannot prevent all metadata changes such as
  `chmod` or timestamp updates, even outside write roots. If a program closes a file
  that says where Git's hooks are, ader [refuses every change](sandbox.md#git-configuration)
  until you open it. Landlock may forbid creating a file next to a protected entry. In
  other directories it can only catch newly created protected names after the call. A
  program might use them before that, and other edits can remain. ader
  [moves such names away](sandbox.md#names-that-ader-moved-away), also a repository that you
  create or move there while a program runs. Prefer a pinned `bwrap` if these differences matter.
- Landlock does not give a private process namespace. Below ABI 6 a program may
  signal another process of the same user. Below ABI 9 native confinement blocks
  creation of UNIX sockets, which can break tools that rely on local daemons.
- ader reads the [Git configuration](sandbox.md#git-configuration) of repositories in the
  project and under the allowed roots. A repository elsewhere on the machine can still name
  a hooks directory inside a writable tree.
- Do not let two aders work in the same directory, or in one inside the other. A
  malicious program that one of them runs can make the other one read, write or remove
  files [outside the project](sandbox.md#project-lock). A single ader is not affected.
- Avoid simultaneous edits by other processes. The [project lock](tools.md#implementing-a-tool-provider)
  coordinates hosts using the same project root in one process. Across processes,
  ader checks [file changes](tools.md#file-changes) and tries to lock the destination
  directory for the final check and update. It proceeds without the lock if locking
  fails or takes over 200 ms. An editor can still write between the check and the
  update. Changes that leave all checked metadata identical can also go unnoticed.
  After a bubblewrap run, ader [applies none of the program's changes](sandbox.md#bwrap-staging)
  if somebody else changed the same files meanwhile.
- The sandbox does not prevent denial of service through CPU, memory, process count
  or disk use. It assumes a working kernel. Replacing the running ader executable
  can break command supervision. Native cleanup with delegated cgroups is unverified.
  See [sandbox details and known limits](sandbox.md#known-limits)
  for kernel requirements, cleanup and backend differences.

## Credentials and redaction

Provider keys authenticate requests to the configured endpoint. Keep them out of
prompts, project files and command arguments. Set [provider variables](../README.md#providers)
in a trusted environment. A project cannot set an API key or base URL in `ader.toml`.
Base URLs must use HTTP or HTTPS and cannot contain user information, a query or a
fragment. Use HTTPS for remote servers.

On Linux, a launcher can instead pass `ADER_CREDENTIALS_FD` with the number (above 2)
of an inherited anonymous pipe. ader reads NUL-terminated UTF-8 `NAME=value` entries to
EOF. Only provider credentials, base URLs and proxy variables are accepted.
Duplicate, unknown or incomplete entries fail startup. ader closes the pipe after
the handover, even on failure. An empty pipe supplies no overrides. Invalid handover data also
prevents argument errors from quoting the command line. `--help` and
`--version` skip the handover.

On Linux, ader tries to make itself non-dumpable at startup to restrict
access to its environment via `/proc`. Child programs receive no credential
pipe. The [environment filter](https://github.com/draht-dev/ader/blob/main/crates/hooks/src/redact.rs) removes
`ADER_CREDENTIALS_FD`, the `ANTHROPIC_`, `OPENAI_` and `OPENROUTER_`
families, secret-looking variable names and the HTTP, HTTPS, ALL and NO
proxy variables, regardless of case.

Every configured provider credential, including inactive keys, must be at least
16 bytes after trimming. Blank values count as unset. A credential equal to all
or part of a [reserved protocol word](protocol-words.md) is refused.
ader masks known values with `[redacted]` in model request bodies, tool results,
session and audit data, temporary output spills, events and normal CLI output. This includes
keys split across streaming text chunks. When signed or opaque response data
contains a credential and cannot be changed safely, ader stops the task.

Redaction matches known text. It also checks environment variables whose names
contain `KEY`, `TOKEN`, `SECRET` or `PASSWORD`, subject to the same length and
protocol restrictions, and every variable that a configured MCP server refers to. It cannot recognize every secret in a file, an encoded
value or output rearranged by a command. Panic diagnostics and the sandbox
helper's own stderr bypass the normal output filter. Restrict reads first.

## Local files

ader creates `.ader/` in the project for its own state, even with `allow.write = []`.
It creates a `.gitignore` there if missing. Treat this directory as sensitive.
Files inside readable roots can be read by tools.

| Path | Contents and controls |
| --- | --- |
| `.ader/sessions/*.jsonl` | One conversation per task, including prompts, responses, tool output and usage. Can contain source text. Use `--no-session` to disable. |
| `.ader/audit.jsonl` | Host calls with compact arguments, outcome, rule, size and timing. File contents are omitted but paths and arguments can be sensitive. Enabled by `hooks.log`. The 8 MiB cap ends logging with a `log_full` record. |
| `.ader/costs.jsonl` | One line per model request with model, tokens and cost, without any text of the task. Written unless `--no-session` is set. See [cost log](router.md#cost-log). |
| `.ader/code-seen.json` | Names, hashes and times of the sources that `tools.code.*` read. Only in projects with a [code graph](code.md). |
| `.ader/removed/` | Protected names that were new after a program under Landlock, such as a `.git`, with everything in them. Each call has a closed directory and a text file beside it. ader never deletes them. See [names that ader moved away](sandbox.md#names-that-ader-moved-away). |
| `.ader/tmp/` | Temporary output too large to return inline and staging work files. Scripts can read regular, single-link spill files even with restricted `allow.read`. Task output cleanup can leave files after a crash or a reported cleanup failure. |

Before each line in `.ader/audit.jsonl` or `.ader/costs.jsonl`, ader checks the open file.
It must be a regular file on the project's file system. ader refuses symlinks. If the file
has more than one hard link, ader leaves its contents and permissions alone, warns once
and turns off that log for the rest of the task.

ader creates both logs with mode `0600`. If group or other permissions are set, ader tries
to set mode `0600` and checks the result before writing. If the change fails or has no
effect, ader warns once per log per task and keeps writing. Other users may then have
access to the log. These checks do not lock the file against a concurrent change between
the check and the write.

Logging is best effort. A warning about a failed log does not
stop a task. The audit log is independent of session logging. Hosts that capture
[JSON or RPC events](events.md) also control their own copies.
