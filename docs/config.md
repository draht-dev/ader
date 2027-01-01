# Configuration layering

ader reads two files, in this order:

1. The global file: `$ADER_CONFIG_HOME/ader.toml` if `ADER_CONFIG_HOME` is set (for tests and
   containers; it must be an absolute path, a relative one is refused because it could name a
   directory of the project), else `$XDG_CONFIG_HOME/ader/ader.toml` (an absolute path), else
   `~/.config/ader/ader.toml`. A file that is plainly absent (nothing there, as for a user who never
   made one) is fine. A path to it that cannot be looked up is not: a dangling symlink on the way
   (also one that dangles because a directory its target passed through, e.g. `realdir` in
   `cfg -> realdir/../store`, was removed), a symlink loop, or a component that cannot be examined
   (permission denied, a file where a directory is expected) is a configuration error naming the
   path, and ader exits with code 2 before any model call. It is never read as "no global file":
   that would silently drop the global rules.
2. The project file `<project>/ader.toml`.

The global file and the directory it lives in cannot be changed by scripts: `tools.fs.write`,
`remove` and `rename` refuse them (and anything created in that directory) however the project
reaches them, also through a symlink named in `allow.write`, and the OS sandbox denies the
same to programs. The same holds for the path that leads to the file: every entry the kernel walks while resolving it is protected: each prefix of the path, each symlink (each hop of a chain) and every directory entered while resolving a link target, also one that is only passed through on the way to a `..` (`cfg -> realdir/../store` protects `realdir`), and every directory above them. None of these can be removed, moved (as source or destination), replaced or created over, or the next run would find a broken path. A write root that lies above the global directory stays usable beside it. Other projects inherit the global file, so a project must not rewrite it.

The lookup is walked like the kernel does: a `..` is applied only after the directory in front of it was found to be searchable, so `cfg -> regular/../store` (`regular` is a file: ENOTDIR) and `cfg -> locked/../store` (`locked` has mode 000: EACCES) are errors naming that component, exit code 2; `missing/../store` with `missing` plainly absent is "no global file" and ader starts (nothing beyond the absent entry is looked at, and creating that entry is refused). A leaf directory that is protected only because the lookup passes through it is protected as an entry, not as a tree: a descendant that `allow.write` grants explicitly stays writable on both backends, because writing there cannot change what the lookup finds. The first lookup entry that is plainly absent is protected with everything below it: `fs.write`, `fs.rename`, `mkdir` or a program creating `missing/note` would create `missing` as a side effect, and with `ADER_CONFIG_HOME=<project>/missing/../store` the next run would find `store/ader.toml`. On both backends a write root granted below a directory that is only walked through is kept as a root of its own when a larger grant (`"."`, `"area"`) encloses it; the directory itself, its siblings in the lookup chain and the link stay unwritable. A path that is protected on its own account (git hooks and config, the global file) still wins over such a nested grant.

Both use the same keys. The global file sets rules for every project; **the project file may
only narrow them**. A project value that loosens a global one is a configuration error naming
the field, the project file and line, and the global file and line, and ader exits with code 2
before any model call. Nothing is clamped silently. (A file that cannot be read or parsed is
still exit 1.) Example:

```
ader.toml:3: budget.tokens: loosens the global rule: 5000 is above the global limit 1000 (set in /home/u/.config/ader/ader.toml:2); a project file may only narrow the global one
```

Only fields the global file sets are constrained. A field it leaves out is free in the project
file, and one that neither file sets keeps its default. Defaults are not rules. Some fields are stricter, because a cloned
repository or another branch could use them against you. A project cannot open these by itself:

- `allow.exec`, `allow.net`, `allow.env_files`, `sandbox.git` and `sandbox.backend = "off"` need your permission, for
  [this project](#settings-for-one-project) or for all.
- `sandbox.bwrap_path`, `sandbox.read`, `sandbox.env` and `[project]` are for the global file only.

## Settings for one project

A project that needs programs lists them in its `ader.toml`. You allow that once:

```console
$ ader trust
The ader.toml of this project asks for more than you allow:
  - start programs: "cargo", "git"

This would allow it in /home/u/.config/ader/ader.toml, for every branch and worktree of the project:

[project."/home/u/app"]
allow.exec = ["cargo", "git"]

Allow this? [y/N]
```

Until then ader exits with code 2 before any model call and names the command. From then on every branch can ask for
the same or less. A branch that asks for more is refused until you run `ader trust` again.

`ader trust` covers `allow.read`, `allow.write`, `allow.exec`, `allow.net`, `allow.env_files`, `sandbox.git` and
`sandbox.backend`. It adds to lists and removes nothing. Change limits such as `budget.tokens` by hand. `-C <dir>` names
another project. It does not write a global file that has a second name (a hard link). Where nobody can answer, as in CI, `ader trust --yes` allows everything the project asks for: use it
only for a checkout you trust.

You can also write a section yourself, also for a project without an `ader.toml`:

```toml
[budget]
tokens = 200000

[project."~/work/app"]
allow.exec = ["cargo", "git"]
allow.env_files = true
budget.tokens = 500000
```

- A section can hold every key except those of `[mcp]`. A value replaces the one from the rest of the global file, in both
  directions. Only `hooks.deny` adds to it. The project's own file can then only narrow the result.
- The name is the folder you start ader in: an absolute path, or one that starts with `~/`. Folders below it need a section of
  their own.
- A section holds for all branches and all Git worktrees of the repository, wherever they are. For a worktree write the path of
  the main checkout, or of any worktree. ader takes a folder for a worktree only if the repository lists it, so a
  downloaded folder cannot claim to be one.
- A main checkout whose repository lies somewhere else (`git init --separate-git-dir`) needs a section of its own, apart from
  its worktrees.
- A section for a path that does not exist on this machine has no effect, but its values have to be valid. Two sections for the same project are an error.
- If you put another project in the same place, the section holds for that one.

## Field by field

"Narrower" is what the project may do; anything else is an error.

| Field | Rule | Project may |
|---|---|---|
| `allow.read` | allowlist | list only paths inside one of the global entries (`.` covers all; `src` covers `src` and `src/a`, not `src2`); `[]` is always allowed. In both files an entry is a path, not a pattern: a `*` in it is an error |
| `allow.write` | allowlist | same as `allow.read` |
| `allow.exec` | allowlist | list only programs the global list has; without a global list only `[]`; `[]` is always allowed |
| `allow.net` | allowlist ([network.md](network.md)) | list only hosts and ports inside one of the global entries (`*.example.com` covers `a.example.com` and `*.a.example.com`, not `example.com`; an entry without a port is one for 443 and 80); without a global list only `[]`: a project cannot open the network by itself |
| `allow.env_files` | safeguard ([budgets.md](budgets.md#env-files)) | set `false`; `true` only when the global file has it, too: a project or a branch cannot open `.env` files by itself |
| `budget.max_file_kb` | limit | set a value at most the global one (the minimum wins) |
| `budget.script_s` | limit | at most the global value |
| `budget.tokens` | limit | at most the global value |
| `budget.read_mb`, `budget.write_mb` | limit | at most the global value |
| `budget.exec_max` | limit | at most the global value |
| `budget.task_min` | limit | at most the global value; may set it when the global file does not |
| `model.max_tokens` | limit | at most the global value |
| `hooks.truncate_kb` | limit | at most the global value |
| `hooks.deny` | deny list | add patterns, never remove one: both lists apply, so `deny = []` changes nothing. No value is an error for loosening |
| `hooks.log` | safeguard (audit log) | not turn it off when the global file turns it on; may turn it on |
| `sandbox.backend` | safeguard (OS sandbox for `exec`) | use `off` only when the global file has it, too; may narrow a global `auto` to `landlock` or `bwrap`; may not switch a global `landlock` or `bwrap` to another value |
| `sandbox.git` | safeguard (the project's `.git`, [sandbox.md](sandbox.md#commits-by-programs)) | set `read`; `commit` only when the global file has it, too: a project cannot let programs commit by itself |
| `sandbox.bwrap_path` | global only | not set it at all, whether or not the global file does (a bwrap binary named by a project would run unconfined and defeat the sandbox); the error is exit 2 and names the project file and line |
| `sandbox.read` | global only | not set it at all, as `sandbox.bwrap_path` (a cloned project could show programs any directory of the user). In the global file: absolute paths or `~/…`, for programs only ([sandbox.md](sandbox.md#toolchains-and-package-caches-in-the-home-directory)). An entry that does not exist is skipped, because a global file is often shared between machines. A relative path is an error, and so is one that leads (`..` and links followed) to the home directory or above it, to ader's configuration or cache directory or a directory that holds one, to the temporary directory, or into `/proc` or `/dev` |
| `sandbox.env` | global only | not set it at all, as `sandbox.bwrap_path` (a cloned project could make programs load what it names). In the global file: names and fixed values; `~/` at the start of a value is the home directory, everything else stays as written (`$HOME` too). An error: a name that looks like a credential or belongs to a provider or a proxy, and `PATH`, `HOME`, `TMPDIR`, `TERM` |
| `model.use` | free | any model as `provider/model`, or a role: a name without a slash, whose chain of models is read from the project's `.draht/router.json` ([router.md](router.md)). Not a security setting; ader's provider check still applies, and keys and base URLs come from the environment |
| `model.effort` | free | any level |
| `model.cache_ttl` | free | either |
| `hooks.hint` | free | either (it only changes the prompt text) |
| `code.graph` | free | name another graph file; the project value wins over the global one. It names a file, not a permission: reading it is checked against the layered `allow.read` |
| `mcp.<name>` of the global file | fixed | not change it; may write `enabled = false` to switch the server off ([mcp.md](mcp.md)) |
| `mcp.<name>` of the project | permitted by the global file | define a server; a stdio server only while the sandbox is on, `env` and `headers` only with variables in `mcp.project_env`, `url` only with a host in `mcp.project_hosts`. The program must also be in the effective `allow.exec`, but that is no error at the start: [the first use fails](mcp.md#servers-of-a-project-file) |
| `mcp.<name>.sandbox` | global only | not set it at all, also not to `true` or on an entry that only switches the server off: `false` runs the server [with the user's rights](mcp.md#outside-the-sandbox) |
| `mcp.project_env`, `mcp.project_hosts` | global only | not set them at all; without them no server of a project file gets a variable, and none may have a `url` |

The effective value of a field both files set is the project's, which is known to be at least as
strict as the global one (`hooks.deny` is the exception: the global patterns, then the project's). For lists this is the intersection in effect: the project list is a
subset of the global one.

The name comparison above cannot see symbolic links. A project entry `src/link` under the global `src` passes it even when `link` points outside. So the resolved paths are compared too, the way the tool host resolves every path (symlinks followed, also through parts that do not exist yet): every resolved project `allow.read` and `allow.write` root must lie inside a resolved global root, otherwise ader exits 2 at start, naming the field, the entry, where it resolves to and the global file. The same check runs again each time a task builds its tool host, so in rpc mode a directory swapped for a symlink between two prompts makes the next task fail with an error instead of widening access.

Command-line flags (`--model`, `--effort`, `--cache-ttl`) apply after layering and are not constrained.

What the budgets count and how `hooks.deny` patterns are written is in [budgets.md](budgets.md).

### Rules for keys that are not built yet

These keys are rejected today. When they arrive they follow these rules, so that a global file
written now keeps its meaning:

- Other allowlists: subset, as `allow.exec`.
- Other limits and budgets (`budget.cost_usd`): minimum wins, as `budget.tokens`.
- Booleans that grant a capability: the project may only turn them off.
