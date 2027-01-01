# Budgets and deny patterns

Both are set in `ader.toml`. How the global and the project file combine is in
[config.md](config.md): a project can only lower a budget and only add deny patterns.

```toml
[budget]
max_file_kb = 1024    # per read or write
script_s    = 60      # per script
tokens      = 200000  # per task, input plus output
read_mb     = 50      # per task
write_mb    = 10      # per task
exec_max    = 200     # per task
task_min    = 30      # per task; no limit when it is not set

[hooks]
deny = ["**/*.pem", "git push*"]
```

These are the defaults, except that `task_min` and `deny` are not set by default. A task is one
`ader -p` run, one `prompt` in rpc mode or one prompt of the [line mode](repl.md); the next one starts
with full budgets.

## What the budgets count

| Key | Counts | At the limit |
|---|---|---|
| `read_mb` | bytes that `fs.read` read from files. A part counts the bytes it covers in the file, not the size of the file. `fs.list` does not count | the call is refused |
| `write_mb` | bytes that `fs.write` wrote, including replacements. A [`changed` refusal](tools.md#file-changes), `fs.rename` and `fs.remove` cost nothing | the call is refused |
| `exec_max` | processes that `exec` started, whatever became of them, and every start of an [MCP server](mcp.md) that is a program | the call is refused |
| `task_min` | minutes since the start of the task, model and scripts together | the task ends |
| `tokens` | input and output tokens of all model calls | the task ends |

1 KB is 1,024 bytes and 1 MB is 1,048,576 bytes. A call may use exactly what is left. `tokens` ends the task
when the limit is reached, because any further request would pass it. A final answer still counts.

A call reserves what it needs before it does anything and is charged what it really used when it
is over. Calls that run in parallel therefore cannot pass a limit together. A call that fails is
charged only what it did: nothing if the file could not be opened or no process could be started,
and the bytes read or written so far if it failed later. While a call runs, all it
reserved counts, so a call next to it can be refused although there would be room again later.

- A read costs the bytes read from the file, not those of the text that comes back. With
  `length: 5` on `abcdé` the text is `abcd`, because the length cuts `é` in two, and the read costs 5:
  a cut character counts.
- In the sandbox a start that fails costs one as well: ader starts its helper first, and a program
  can print and exit just like a sandbox that could not be set up.

### A refused call

It throws a `Violation` in the script and is a line in the audit log. Nothing of it was done.

| Field | Value |
|---|---|
| `kind` | `policy` (an `allow` rule), `budget`, `deny` or [`changed`](tools.md#file-changes) |
| `rule` | the key, e.g. `budget.write_mb` or `hooks.deny`, or the function name for `changed` |
| `limit` | the configured value for `budget` only |
| `used` | for `budget`, what the task would have used with this call, in the same unit and rounded up, so it is always above `limit` |
| `message`, `hint` | what was refused, how much is left, and what to do instead |

ader checks `allow` rules, budgets, deny patterns and file changes in that order.
It reports the first refusal.

### A task that ends

When `task_min` is over, a running script, the program it waits for and a running model request
are stopped, and nothing more is started. The task then ends as it does for `tokens`: a last
message says how far it got, the exit code is 3, and json and rpc mode send `budget_exceeded` with
the `rule`. The session log is complete, with the result of the script that was stopped and a
summary with `budget_rule`. A final answer that is already there is not thrown away.

### The note at 80 %

When a task has used 80 % of `tokens`, `read_mb`, `write_mb`, `exec_max` or `task_min`, ader adds
one line to the end of the next tool result, once per budget and task:

```
Budget note: budget.read_mb is at 82 % for this prompt (41.2 of 50 MB read). Read only the parts you still need.
```

The limits are part of the system prompt. What is used of them never is, and no message that was
already sent is changed, so prompt caching is not affected.

### What the budgets do not cover

- **Programs.** What a program started by `exec` reads or writes is not counted. An allowed
  program can fill the disk.
- **Many empty files.** `write_mb` counts bytes, not files or directories.
- **ader's own files.** Cut output in `.ader/tmp/`, the audit log and the session log have limits
  of their own. Reading one with `fs.read` counts.
- **The network.** What `tools.net.fetch` sends and receives is not counted and not matched by deny
  patterns. It has [limits of its own](network.md).
- **Tools that are not built in** (MCP, code graph) are not counted and not matched by deny
  patterns. Only the start of an MCP server that is a program is treated like one of `exec`.
- **A stopped model request** may still be billed. Once ader has handed all of it to the connection,
  its cost is unknown, and so the task's. Stopped before that, it counts as nothing.

## Deny patterns

`hooks.deny` refuses paths and commands that `allow` would let through. An entry is

- a **path pattern** if it contains `/`: `**/*.pem`, `secrets/`, `./id_rsa`
- a **command pattern** if it contains a space: `git push*`, `npm publish*`

An entry with both or with neither could be either and is an error. Say which one it is with
`path:` or `exec:`: `path:my files/*`, `exec:rm -rf /*`, `exec:shutdown*`.

The wildcards are `*` (any text), `?` (one character) and, in paths, `**` (any number of
directories). In a path `*` and `?` do not match `/`; they do match a leading dot. `[...]`, `{...}`
and `\` are errors, as is a pattern that could never match, such as an absolute path or two spaces
in a row. Errors name the line and the field.

### Paths

A path pattern is relative to the project root. It covers the entry it matches and everything
below it, so `secrets/` and `secrets/**` mean the same. ASCII upper and lower case are the same.

It applies to every path given to `fs.read`, `fs.write`, `fs.remove`, `fs.rename` (both ends) and
`fs.list`. The path is checked as the script wrote it and as it resolves, so `./`, `..`, an
absolute path or a symlink to a denied file does not get past a pattern. A pattern that starts with
plain names also covers what these names lead to: with `link/secret*` and `link` pointing to
`data`, `data/secret1` is denied as well, and the link cannot be moved or removed. A link is found by
the spelling in the pattern: write `link` as the link is called. A rule follows links as they are at
the time of the call.

A directory that contains a denied entry cannot be renamed, and neither can one whose content would
get a denied name. ader looks through the whole directory for this.

`fs.list` leaves denied entries out, does not enter denied directories, and says how many entries
it left out in `denied`. A denied directory counts as one.

### Commands

A command pattern is compared with the program name and its arguments, joined by single spaces. It
must match all of it: `git push` denies only the bare command, `git push*` also
`git push origin main`. `*` matches spaces and slashes too. Case matters. The `command` of an
[MCP server](mcp.md) is checked the same way when the server is started.

### What programs see

Programs in the [sandbox](sandbox.md) cannot read or change what is denied either. ader looks for it before each
program starts, in everything that `allow.read` and `allow.write` cover. Opening a denied file fails with "Permission
denied". The same holds for what a link with a denied name leads to, under every name. With Landlock a program can still
list the names in a denied folder and change the
[permissions of a denied file](sandbox.md#native-split-grants-with-fail-closed-scan-and-detection-afterwards). With
bubblewrap it cannot.

- **Programs that need the file can fail.** A tool that loads a `.env` file may stop because it cannot read it.
- **Moving a folder.** A program cannot move a folder that holds something denied. With bubblewrap `mv` fails and can leave
  copies of the other files at the new place. `tools.fs.rename` moves a folder with a `.env` file in it.
- **Git.** If programs [may commit](sandbox.md#commits-by-programs), they can replace or remove what stands in for a denied
  file, because Git would otherwise stop half-way. ader then refuses the whole call and changes nothing. So a switch, merge
  or reset that changes a denied file is for you to do.
- **Git and denied folders.** Nothing stands in for a denied folder. If Git has to change or remove a file in one, or to
  replace the folder or one above it, it stops half-way, and ader keeps what Git wrote until then. Those files then have the
  content of the other branch while `HEAD` stays where it was. As always with Git, that includes ignored files which the
  other branch has too. `git checkout -f` only warns if it cannot remove a file there: it switches, and the file stays as an
  untracked one. Git also stops half-way in folders that are read-only or [protected](sandbox.md#git-configuration). Do these
  operations yourself.
- **New files.** A program can create a file with a denied name, for example with `cp .env.example .env`. The next program
  no longer sees what is in it.
- **With Landlock**, a program cannot create entries directly in a folder that holds something denied, as in the
  [project root](sandbox.md#native-split-grants-with-fail-closed-scan-and-detection-afterwards).
- A folder that ader cannot list is hidden as a whole.
- `exec` is refused if these folders hold more than a million entries, or with bubblewrap if more than 2,000 of them are
  denied.

### `.env` files

Files called `.env` or `.env.<something>` are denied by default, in every folder. Not denied are names that end in
`.example`, `.sample`, `.template`, `.dist`, `.defaults` or `.schema`, and folders called `.env`. `.envrc` is not denied: add
`**/.envrc` to `deny` if yours holds secrets.

Some tests need the real file. Only your [global file](config.md) can open these files. Do it for the one project that needs
it:

```toml
[project."~/work/app"]
allow.env_files = true
```

`env_files = true` under `[allow]` opens them in all projects.

### What deny patterns are not

- **Without a sandbox they do not hold programs.** With `sandbox.backend = "off"`, and for an MCP server with
  `sandbox = false`, a program can read and change every denied file.
- **The Git history stays readable.** `git show HEAD:.env` prints a file that was once committed.
- **What appears later is not hidden.** A program that is already running, such as an MCP server, can read a denied file that
  somebody creates meanwhile.
- **A command pattern sees only the command that `exec` starts**, not what a script, a shell, a
  Makefile or an npm script runs inside.
- **A command can be written in another way.** `git -C . push` does not match `git push*`;
  `git *push*` matches it, and also `git log push`.
- **A pattern that starts with a wildcard goes by names.** If `a/secrets` is a link to `vault`, then
  `**/secrets/*` denies `a/secrets/key` but not `vault/key`. Deny the real place too.
- **A hard link is another file name** for the same content. One that is there already is not found.
- Names are compared byte by byte: the same letter in two Unicode forms is two names.
