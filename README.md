# ader

A fast, minimal coding-agent harness in Rust. The model sees exactly **one tool:
`codemode`**. It writes JavaScript that runs in a capability-free sandbox and
reaches the outside world only through the host functions the project allows in
`ader.toml` (`fs.read`, `fs.write`, `fs.list`, `fs.rename`, `fs.remove`, `exec`). There
are no separate read, write, edit or bash tools.

ader is a standalone product. It stays compatible with
[draht](https://github.com/draht-dev/draht) where that is cheap: a draht-style
`--mode rpc`, reading `.draht/router.json` and `.draht/mcp.json`, and shared
codemode conformance fixtures.

> Status: M2 in progress. Plan, scope and milestones:
> [draht-dev/ops#198](https://github.com/draht-dev/ops/issues/198).
> Work is tracked in this repo's issues and milestones (M1 to M4).

## Planned v0.1

- One static binary (Linux x86_64/arm64 musl, macOS arm64), millisecond start, small RSS
- Modes: `ader -p "<task>"`, `--mode json`, `--mode rpc`, a simple line REPL (no TUI in v0.1)
- Providers: Anthropic and OpenAI-compatible, API keys from the environment only
- Script boundary: `rquickjs`, limits on memory, time and output
- Tool boundary: Landlock + seccomp on Linux, bubblewrap fallback
- Built-in hooks and budgets, typed violations reported back to the model
- Prompt caching by design: byte-stable prefix, append-only history
- No telemetry

## Modes and configuration

- `ader -p "<task>"` prints the final answer; `--mode json` streams one JSON event per line;
  `--mode rpc` takes JSONL commands on stdin. Event schema and RPC protocol:
  [docs/events.md](docs/events.md).
- A global `~/.config/ader/ader.toml` sets rules the project `ader.toml` may only narrow:
  [docs/config.md](docs/config.md).

## Install

The repository is private for now, so releases need authentication. With the
[GitHub CLI](https://cli.github.com) logged in:

```sh
set -e
gh release download v0.1.0 -R draht-dev/ader -p 'ader-*' -p SHA256SUMS -D ader-dl
ADER_RELEASE_BASE_URL=file://$PWD/ader-dl sh install.sh 0.1.0   # install.sh from a checkout
```

Once the repository is public, one line does it (`-f` makes a 404 fail instead of running an
error page; the `--proto` flags keep the bootstrap on HTTPS, as the installer does itself):

```sh
curl --proto '=https' --proto-redir '=https' --tlsv1.2 -fsSL \
  https://github.com/draht-dev/ader/releases/latest/download/install.sh | sh
```

The installer verifies the SHA-256 checksum and installs `ader` to `~/.local/bin`
(`ADER_INSTALL_DIR` changes that; it never uses sudo). Pass a version to pin it:
`sh install.sh 0.1.0`. Builds: Linux x86_64 and arm64 (static musl) and macOS arm64.
Details: [docs/release.md](docs/release.md).

## Tool discovery

Every tool a task can call is in one catalog, built when the task starts: the built-in
functions plus any namespace a later slice registers (`tools.mcp.<server>.<tool>`,
`tools.code.*`). The same catalog renders the TypeScript declarations in the cached prompt,
answers `api()` and decides what a script can call. It is sorted and immutable, so the prompt
prefix is byte-identical for the same tools, whatever order they were registered in and
whatever order their schema keys have.

Inside a `codemode` script, `api()` lists the callable names. `await api(...)` answers in
TypeScript, one argument per question:

- `api("fs.read", "exec")`: tools by name, with their whole description. A bare name
  (`read`) or a server's own name (`github.list_issues` for `mcp.github.list_issues`) works
  if it names tools; case, `/` and `__` instead of `.` are accepted.
- `api("fs")`: a namespace, with signatures; a large one (over about 6000 characters) comes
  as an index of tool names to look up.
- `api({ query: "what you want to do", namespace?, limit? })`: a search ranked by name,
  description, parameters and namespace text. The best two hits come as signatures, the rest
  as one line each. `api({ namespace: "fs" })` is the same as `api("fs")`.

Looking a function up doesn't run it or grant permission.

Built-in names (`exec`, `fs.*`) and the discovery global are reserved: a server or tool that
would take one is renamed (`exec_2`), never the built-in. Tools from other sources run
through the same hook pipeline as built-ins (policy, budget, redaction, truncation, audit).
Queries are limited to 1024 bytes and 32 terms, and `api()` stops at the script deadline.

`budget.declaration_tokens` in `ader.toml` controls how many TypeScript declarations
appear up front (default `1200`, estimated at four characters per token), cheapest first
and rotating among namespaces. The tools left out are named in an index (a namespace with
many of them as `mcp.github.* (300 tools)`). Set it to `0` to keep only that index and the
runtime types. The index and runtime types are outside this estimate. `budget.tokens` still
counts actual usage across the whole task.

### Limits on tool metadata and results

A server's tool metadata and results are untrusted, so they are bounded once, where they enter,
and everything downstream only sees bounded data. When the catalog is built:

| What | Limit |
| --- | --- |
| Description of a tool, an overload, a schema node (`description`) or a namespace | 4 KiB (`MAX_DESCRIPTION_BYTES`) |
| Instructions of a namespace | 16 KiB (`MAX_INSTRUCTIONS_BYTES`) |
| All of those texts of one catalog together | 8 MiB (`MAX_CATALOG_TEXT_BYTES`); later texts are dropped |
| Nesting of a schema | 64 levels (`MAX_SCHEMA_DEPTH`) |

Longer text is cut on a character boundary and ends with `… [truncated]`. The task's secrets
are replaced first, so a cut never leaves part of one; a catalog built without them keeps its
texts whole until it is sanitized for the task. The last step before anything leaves the host
(to the model, a script or the audit log) is redaction, then the size cap: one `api()` answer
is at most 64 KiB (UTF-16 code units) after redaction, and a cut answer ends with the
truncation marker, which the host adds after redaction. The audit line is redacted as a whole,
`result_bytes` and `duration_ms` included. A provider's own `full_output` key is dropped when a
result is cut; only the host sets it.

At run time, a provider result is cut to `hooks.truncate_kb`; its full text goes to a spill file
only while the task's spill budget (256 MiB, shared with `exec` output) has room, else it is cut
without `full_output`. A result is dropped, and a partial spill file deleted, when the script's
deadline passes or the task is cancelled. A spill's budget is given back only when its bytes are
provably gone: ader keeps the file open, unlinks the name only while it still refers to that
file, and refunds only when no link is left, so a hard link, a rename or a move keeps the bytes
charged. The task's spill directory is scratch
space: whatever is in it is removed when the task ends, and nothing outside it is touched.

Threat model of that removal: it defends against anything a script can do to the project tree
under the sandbox, which is renaming, replacing with links, changing permissions and building deep
trees. A sandboxed script cannot make mounts (bwrap's mounts stay in its own namespace, and the
Landlock backend's seccomp filter denies `mount` and `unshare`); with the sandbox backend `off` a
script can do anything anyway. The mount checks below are therefore defense in depth, not the
primary boundary. The guarantee, exactly:

- The project root is opened once when the task begins and that descriptor is held. Spill
  directories and files are made relative to it, never by path, and the removal starts from it and
  never resolves the project's path again, so renaming the project and putting a link in its place
  leads nowhere. `.ader`, `tmp` and the task directory are opened relative to it with
  `O_NOFOLLOW`, and everything is removed by `unlinkat` relative to descriptors. Without a root
  descriptor no spill file is made.
- No link is followed: a link inside is removed as a link and its target is untouched. A link, a
  missing directory or another file system at `.ader`, `tmp` or the task directory means nothing
  is removed, and that is reported, because the task's files are still somewhere.
- It stays on the project's file system and mount, like `rm --one-file-system`: every opened
  directory (checked on the descriptor, before any `chmod`, `unlink` or descent) is compared with
  the project root's device and, on Linux 5.8 and later, mount id; a mismatch is reported and
  nothing at or below it is changed or removed. Elsewhere only the device is compared and a
  same-device bind mount cannot be recognized.
- The task directory is the one that was opened, not whatever has its name now: the held
  descriptor's device and inode must match when it is opened, and the name is looked at once more
  just before the final `rmdir`, and the `rmdir` is made only when that look confirms it: a
  directory that took the name, or a look that fails, leaves the name alone and is reported. One
  window remains, between that look and the `rmdir` itself, and only a directory that is empty
  at that moment is removed in it. A task directory whose identity cannot be read is not touched.
- The audit log is written through the same held root. A project root that cannot be opened as a
  descriptor (no read permission) gets no audit log for the run, with one warning, rather than
  one written by path into whatever has replaced the project.
- Directories more than 256 levels below the task directory (its children are level 1; level 256
  is removed, 257 is not) are left exactly as they are, with no `chmod` and no descent, and
  reported once per subtree; the task directory then stays, and so does the shared `tmp`.
- Directories the user cannot read or write (a program's `chmod 0500` or `0000`) are made
  accessible to their owner first, through a pinned descriptor that was checked to be on the
  project's mount (Linux only; elsewhere a directory that cannot be opened is reported).
- Whatever is left, for any of these reasons, is reported once, with a shortened path (first and
  last component and how many lie between; long names by their length) and with registered
  secrets redacted: as one `@cleanup` line in the audit log, which is opened relative to the held
  project root, only after `.ader` and the log file are checked to be on the project's device and mount, and never created by path, or on stderr when there is no log, it is full,
  unusable, not yet created, on another mount, or the line does not fit an entry. A script's
  output that cannot be kept because its spill directory or the project root cannot be used (no
  descriptor, no file; nothing is made by name) is reported the same way, once.
Numbers that spell a registered secret, in either the
JSON or the JavaScript rendering, are redacted in results, in the audit log and in the generated
`omitted_bytes`.

A script that runs out of memory is reported as `Memory` (`MemoryLimit`) when the runtime raises
its out-of-memory error. Inside a promise job QuickJS can instead throw `null` and leave the
script's main promise pending. While that exception is pending ader tries one allocation of
64 KiB (once per such exception, and never again after it has failed); if it fails the run stops
and is reported as `Memory`. This is best effort: a failure that left room before the probe keeps
the older error (`never finished` or `threw a non-Error value`), and a script that throws `null`
on purpose while fewer than 64 KiB are free can be reported as `Memory`.

A provider declares how its tools touch the project (`ToolProvider::project_access`): `None`
(pure metadata such as discovery; no lock), `Read` (the shared project lock, like `fs.read`) or
`Write` (the exclusive lock, like `fs.write` and `exec`). The host holds that lock from before the
provider's policy check until the call is complete, so a writing provider waits for a running
`exec` and built-in writes wait for it. A provider that declares less than it does is not protected.
The lock is process-local: another `ader` process or an editor on the same tree is not excluded.
No provider body starts once the deadline has passed, the task is cancelled or the script has ended.

## Develop

```sh
nix develop        # or: direnv allow
cargo test
cargo run
```

## Evals

[`evals/spike0`](evals/spike0) holds the Spike 0 kit: 11 small coding tasks with
objective checks (T9–T11 are the harder ones), run against draht with its 4 standard tools,
with codemode only, and with codemode plus a prompt hint. It becomes ader's eval suite later.
Results: [draht-dev/ops#198](https://github.com/draht-dev/ops/issues/198); raw data on the
branch of [draht-dev/ader#20](https://github.com/draht-dev/ader/pull/20).

## License

MIT
