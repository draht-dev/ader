# Tools inside codemode

Use `await` for each `tools.*` call. Pass one object, for example
`return await tools.fs.read({ path: "README.md" })`. Paths start at the project
root. A `?` marks an optional field. A policy refusal throws a `Violation` with
the rule and a hint. [Budgets and deny patterns](budgets.md) also apply.

| Name | Arguments | Result | What can go wrong |
| --- | --- | --- | --- |
| `tools.fs.read` | `{path, offset?, length?}` in bytes | UTF-8 string, or `{text, redacted: true}` for masked text. A range gives `{text, offset, bytes, total_bytes, eof, redacted?}`. | Needs `allow.read` and a regular file. Read large files in parts. Minimum length is 4. |
| `tools.fs.list` | `{path?, recursive?}`, default `.` and one level | `{entries, truncated, total?, denied?}`. Up to 5,000 entries with `path`, `type` and `size`. | Needs `allow.read`. Recursive lists skip `.git` and ignored files. |
| `tools.fs.write` | `{path, content}` | Creates or replaces a file and returns `{bytes}`. | Needs `allow.write`. Refuses protected paths, [changed files](#file-changes) and writes over `budget.max_file_kb`. |
| `tools.fs.rename` | `{from, to}` | Moves a file, link or directory and returns `{renamed}`. | Both paths must pass `allow.write` and be unprotected. Refuses to replace a [changed file](#file-changes). |
| `tools.fs.remove` | `{path}` | Deletes a file, link or empty directory and returns `{removed}`. | Needs `allow.write`. Refuses protected paths, [changed files](#file-changes) and nonempty directories. |
| `tools.exec` | `{cmd, args?, cwd?, stdin?, timeout_s?}` | `{code, stdout, stderr, timed_out, truncated}` plus optional [output files](#large-results-and-output-files). | Use a bare program name in `allow.exec` and an allowed directory. The [sandbox](sandbox.md) can block the program or its actions. |
| `tools.net.fetch` | `{url, method?, headers?, body?}`, default GET | `{status, url, headers, body, truncated}`, even for HTTP errors. | Each host must pass [`allow.net`](network.md). Credentials, oversized bodies and invalid UTF-8 can stop a call. |
| `tools.code.exports` | `{file?, unreferenced?}` | Exports with status `used`, `unreferenced` or `uncertain`. | A stale [graph](code.md) or an answer too large to return fails the call. |
| `tools.code.references` | `{symbol}` in `file:name` form | Uses of a symbol, with file, line and kind. | Unknown or ambiguous symbols fail. Check `incomplete` for repeated calls. |
| `tools.code.importers` | `{file}` | Files that import or re-export this file. | Unknown files fail. All three graph tools see only files in `allow.read`. |
| `api()` | None, or names and [queries](#looking-up-a-tool) | Names immediately, or `await` the documentation for a query. | At most 32 arguments and 1,024 UTF-8 bytes per name or query. |
| `text(value)` | One value | Adds it to the script output. Returns `undefined`. | Long output is cut. Over 64 MiB fails the script. |
| `console.log(...values)` | Any values. Also `info`, `warn` and `error`. | Adds one line to the script output. Returns `undefined`. | Same output limits as `text()`. |
| `store(key, value)` | String key and JSON value, or `undefined` to delete | Saves a value for later scripts in this task. Returns `undefined`. | Invalid keys or values fail. Limit 256 KiB per value and 1 MiB total including keys. |
| `load(key)` | String key | Saved value or `undefined` if absent. | A non-string key fails. |
| `// @options:` | First line only, for example `// @options: {"timeout_ms": 30000, "max_output_tokens": 2000}` | Can lower either or both limits for this script. | Unknown fields or invalid JSON fail. Use integer milliseconds from 1 to 2,147,483,647 and a nonnegative safe integer token count. |

`api()` tells you what is available here. A call of a function that does not exist,
such as `tools.fs.readFile`, fails with the names of those that do. Use
`await api("fs")` to find their arguments. The network tool
needs at least one host in `allow.net`. The graph tools need a readable graph
when the task starts.

If a script times out early, check its first line. A `timeout_ms` of 300
stops it after 0.3 seconds even if `budget.script_s` allows 60 seconds. The
error's `rule` names the limit that ended the script.

The [catalog](https://github.com/draht-dev/ader/blob/main/crates/tools/src/catalog.rs) is fixed for one task. It drives
the prompt's TypeScript declarations, discovery and host dispatch. The
sanitized catalog is sorted by identifier. Registering the same tools in a
different order leaves the declarations unchanged. Looking up a function
neither invokes it nor changes its [permissions](security.md#tool-boundary).

[Discovery](#looking-up-a-tool) · [Catalog limits](#catalog-limits) ·
[File changes](#file-changes) ·
[Output files](#large-results-and-output-files) ·
[Cleanup](#cleanup-guarantees-and-limits) ·
[Tool providers](#implementing-a-tool-provider) ·
[Memory errors](#diagnosing-script-memory-errors)

## Looking up a tool

In a script, `api()` returns a copy of the callable names synchronously.
With arguments it returns a promise for TypeScript documentation. One call
can ask several questions.

```js
const names = api()
const docs = await api("fs.read", "exec")
const files = await api({ namespace: "fs" })
const matches = await api({ query: "list files", limit: 3 })
return { names, docs, files, matches }
```

| Request | [Discovery](https://github.com/draht-dev/ader/blob/main/crates/tools/src/discovery.rs) behavior |
| --- | --- |
| `api("fs.read")` | Show signatures and full documentation for a named tool. Exact identifiers win. |
| `api("read")` | Show up to five matching tools. An unmatched string starts a search. |
| `api("fs")` or `api({ namespace: "fs" })` | Try full documentation, then shorter signatures, then an index of names if the signatures exceed 6,000 UTF-16 code units. |
| `api({ query, namespace, limit })` | Search by name, description, parameters and namespace text. Both `namespace` and `limit` are optional. |

A leading `tools.` is optional. Loose matching accepts case changes, `/` or
`__` in place of dots, original source names and namespace aliases. For
identifiers starting with `mcp.`, it also tries the name without that prefix.
Invoke the identifier from the catalog, even if a different spelling found it.

[Search](https://github.com/draht-dev/ader/blob/main/crates/tools/src/ranking.rs) uses BM25 and up to 32 distinct
query terms. A namespace filter excludes its shared text from ranking.
If the requested namespaces fit in full, the answer shows their documentation
instead of ranking, even for a small `limit`. Otherwise the best two hits get
signatures and the rest get one line each. The default is six hits. A
positive numeric limit rounds up and tops out at 50.

### Discovery limits

- One lookup takes up to 32 arguments after flattening one array level.
  Each name, namespace and query can be at most 1,024 UTF-8 bytes.
- Namespace instructions in a lookup are limited to 400 UTF-16 code units.
  A documentation answer has at most 65,536 UTF-16 code units after masking,
  including the host's `// truncated: true` notice when cut. Ask for a more
  specific name to see omitted details.
- A cancelled or expired script cannot obtain a successful lookup. The
  host checks again after constructing and redacting the answer.

### Which declarations enter the prompt

[Declaration selection](https://github.com/draht-dev/ader/blob/main/crates/tools/src/prefix.rs) takes the built-in
functions first (`exec`, `fs.*`, `net.fetch`), then those of other sources. In
both groups it rotates among namespaces, considering the smallest signatures in
each first. The default budget has room for all functions of ader itself, the
code graph included. The estimate
charges whole declarations, indentation and wrappers at four UTF-16 code
units per token, rounded up. Runtime types and an index of omitted tools sit
outside this estimate. More than twelve omitted tools in a named namespace
become one wildcard entry with a count. Setting
[`budget.declaration_tokens`](reference.md) to zero keeps the index and
runtime types. Actual usage still counts toward the task's token budget.

## Catalog limits

| Input | Treatment |
| --- | --- |
| Tool path | At most seven namespace segments above the tool. Normalize each segment to a JavaScript identifier, cut the base to 100 bytes and number collisions. |
| Tool, overload, namespace or schema node description | 4 KiB each |
| Namespace instructions | 16 KiB each |
| All descriptions and instructions together | 8 MiB per catalog. Later texts can be cut or dropped. |
| Schema containers | Replace containers deeper than level 64 with `{}`, counting the root as zero. |

Built-ins and their namespaces keep their names. Other normalized names
that collide take suffixes such as `_2`. Duplicate original tool paths and
the top-level namespace `tools` are rejected. The discovery global `api`
dispatches through `@api`, which no tool identifier can use. A tool called
`tools.api` is separate from that global.

The task rejects secrets in names, aliases and generated identifiers. It
masks descriptions, instructions and schema values, including keys and
numbers. A collision between masked schema keys is an error. Text limits
apply after masking. Cuts respect UTF-8 boundaries and use `… [truncated]`
when there is room. A catalog built without the task's redactor keeps the
texts until sanitization. Only a sanitized catalog can reach the prompt or
tool host.

## File changes

If a file changed since the conversation last read or wrote it, replacing or
removing it throws a `Violation` with `kind: "changed"`. Read the whole file again
with `tools.fs.read` and apply the edit to the current text. Changes by `exec` and MCP
servers count too. The check costs no write budget. You can still write a file
you never read or wrote, or recreate one that disappeared.

ader remembers versions by resolved path across scripts and, in [line mode](repl.md),
across prompts until `/new`. Each RPC prompt starts fresh. Versions follow
`tools.fs.rename`, including files inside a moved directory. After a whole read
or write, identical bytes pass even if the timestamps changed. A partial read
records only file metadata. It updates a known, changed version only if
`budget.max_file_kb` prevents a whole read.

`tools.fs.write` normally writes a temporary file in the destination directory and
renames it into place once the write succeeds. A failed write leaves the old file
unchanged or, for a new file, leaves no file. Except on `changed`, bytes written
still count toward [`budget.write_mb`](budgets.md). A new file gets mode `0666`
filtered by the umask.
A replacement keeps the old permission and sticky bits, without set-ID bits. It has
a new inode and does not copy extended attributes or access control lists.
Writing through a symbolic link follows its checked target. Replacing a hard link
leaves the other names pointing to the old file. If a replacement cannot keep
the owner and group, the host refuses the write to a hard link.

If the directory or a mount prevents replacement, or replacement would change the
owner or group, the host can update a file with one link in place. It first saves
the bytes it might overwrite. If it cannot read them, it refuses the write. It
changes the length last and restores the original bytes and length on failure.
An error during restoration warns that the file may be damaged. Other processes
can see an in-place write in progress. Neither method calls `fsync` or guarantees
recovery after a crash.

`tools.fs.rename` replaces an existing target file. It checks the source before
creating missing destination directories. If the move fails, the host removes
the empty directories it created.

## Large results and output files

The [engine](https://github.com/draht-dev/ader/blob/main/crates/engine/src/lib.rs) limits one serialized host reply
to 32 MiB including the JSON envelope. A larger reply becomes a call error
even if each field is within its own limit. Workers pause before starting
more calls when queued replies reach 64 MiB. Calls already running can
still add replies. A script can have up to 1,024 unanswered calls. Their
serialized arguments have a 64 MiB limit, except that a single call can
start when the queue is empty.

The host may keep a longer, masked copy of output under
`.ader/tmp/<task>/`. This is scratch space. Use the returned project-relative
path with `tools.fs.read` during the task. The [local file rules](security.md#local-files)
describe which files remain readable under restricted permissions.

| Source | Inline result | Output file and limits |
| --- | --- | --- |
| Tool provider | Each declared string field is masked, then cut at `hooks.truncate_kb` on a character boundary. | Save the entire masked field if it fits the remaining allowance. If space runs out, return the cut field without a path. A write failure is an error. |
| [`exec`](https://github.com/draht-dev/ader/blob/main/crates/tools/src/exec.rs) | Separate stdout and stderr limits. The raw cut accounts for a secret spanning the boundary. Omitted bytes refer to raw output. | Stream a masked copy. Reaching 64 MiB per stream or exhausting the shared allowance stops the program and sets `output_cap_hit`. The file can only cover output captured before the stop. |
| [Script output](https://github.com/draht-dev/ader/blob/main/crates/engine/src/output.rs) | The script's combined output uses the [engine's inline limit](security.md#script-boundary). | A separate 256 MiB per task, at most 64 MiB per script file including error text. Printing beyond 64 MiB fails the script. The result distinguishes full, partial and unavailable copies. |

Provider fields and `exec` share a **256 MiB task allowance**. A cut
result carries `truncated: true`, `omitted_bytes` and, when retained,
`full_output`. A field can have its own prefix, for example
`stderr_omitted_bytes` and `stderr_full_output`. When cutting a provider
result, the host removes supplied truncation metadata for the declared
fields before adding its own. A provider cannot supply the path for a cut
field. Numeric values that spell a registered secret in JSON or JavaScript
are masked, including generated omission counts and audit timing and size
fields.

The [pipeline](https://github.com/draht-dev/ader/blob/main/crates/hooks/src/pipeline.rs) drops a result on timeout or
cancellation. An interrupted provider write triggers removal of the partial
file. To refund reserved space after a failed write, the host checks the
name against the still-open file's device and inode, unlinks it and checks
for zero remaining links. A rename, move or hard link can leave the bytes
charged. A successful write consumes its allowance even if something
deletes the file later.

## Cleanup guarantees and limits

[Task storage](https://github.com/draht-dev/ader/blob/main/crates/hooks/src/state.rs) holds the project root open.
It creates private task directories and output files relative to directory
descriptors. If the root cannot be opened, there is no fallback to creating
files by path. Audit logging also needs a held root. An unusable log is
reported without stopping the task.

[Cleanup](https://github.com/draht-dev/ader/blob/main/crates/hooks/src/teardown.rs) runs when the host is dropped.
It tries to remove **everything inside the task directory**, including
entries a command added. A crash can leave the directory behind.

1. Starting from the held project root, open `.ader`, `tmp` and the task
   directory in order without following symlinks. A missing, linked or
   inaccessible component blocks removal through that path. Renaming the
   project and putting a symlink at its former location cannot redirect
   the walk.
2. Check the task directory's device and inode against the descriptor held
   since creation. If identity cannot be established or differs, leave it
   alone. Check again immediately before removing its name. A swap between
   that check and removal can still remove an empty replacement directory.
3. Walk by descriptor and remove entries with `unlinkat`. Remove symlinks
   as links. Check directory device and, where available, mount ID before
   descent or permission repair. Leave other mounts alone. Without mount IDs
   (including Linux before 5.8), a bind mount on the same device cannot be
   distinguished. These checks supplement the [sandbox](sandbox.md). A
   program running with the sandbox disabled can act outside this boundary.
4. On Linux, permission recovery can restore owner access even to a directory
   with mode `0000`, using a pinned descriptor. On systems without that
   recovery, unreadable directories may remain. A child of the task directory
   is level one. Level 256 is eligible for removal. At level 257 the whole
   directory subtree is left untouched, without a mode change or descent.
5. Remove the task directory only after complete cleanup, then try removing
   the shared `tmp` directory if empty. Files moved outside the task directory
   and other links to them can survive.

Each cleanup problem gets one redacted `@cleanup` audit entry, or a stderr
diagnostic if logging is off, full, unsafe, unavailable or the entry is too
large. The [audit writer](https://github.com/draht-dev/ader/blob/main/crates/hooks/src/audit.rs) checks the state
directory and log against the held root's device and mount. Deep subtrees
are reported once at the cutoff. Long paths show the first and last
components and the count between them. Names over 80 bytes are represented
by their byte length. An unavailable script output directory is remembered
and reported once.

## Implementing a tool provider

Register a [`ToolProvider`](https://github.com/draht-dev/ader/blob/main/crates/tools/src/lib.rs) for the source of its
catalog entries. It is trusted Rust code. Its `project_access` declaration
determines which [project lock](https://github.com/draht-dev/ader/blob/main/crates/tools/src/lock.rs) surrounds the
call.

| Access | When to use it | Lock |
| --- | --- | --- |
| `None` | Pure metadata, no project access | None |
| `Read` | Only read project files, like `fs.read` | Shared |
| `Write` | Create, change or remove files, or run programs, like `exec` | Exclusive |

The host prepares `log_args` and `truncate` before locking. Keep those
methods free of project access. The default audit arguments are just the
argument names. Declare every potentially large result string for truncation.
Other fields must be bounded by the provider.

The host requires an argument object. It acquires the declared lock before
`policy`, then runs `budget` and `call`, holding the lock through result
processing. Check permissions in `policy` and return a violation on refusal.
The host checks cancellation and the deadline again before entering
`call`. A successful script waits for calls it never awaited, within the
deadline. A failed script signals those calls to stop. A running provider
must cooperate with cancellation.

A namespace whose tools are known only at run time is registered with
[`with_late_namespaces`](https://github.com/draht-dev/ader/blob/main/crates/tools/src/late.rs). The prompt names it, and
the provider's `list` runs when a script first asks for it. A provider that needs
a program to stay up between calls starts it with a
[`Launcher`](https://github.com/draht-dev/ader/blob/main/crates/tools/src/service.rs), which applies the rules of `exec`.

Hosts in one process share a lock for the same canonical project root.
Understating access can permit races. Another process, including another
ader instance or an editor, is outside the lock. A provider panic becomes
an audited `ProviderPanic` and disables its source for the task. Later calls
fail with `ProviderDisabled`. Rust panic diagnostics can still reach stderr.

## Diagnosing script memory errors

[QuickJS](https://github.com/draht-dev/ader/blob/main/crates/engine/src/quickjs.rs) allocation failures normally
surface as `Memory` (`MemoryLimit`). In a promise job, QuickJS can instead
throw null and leave a promise pending. While that exception is pending,
ader probes with one 64 KiB allocation. A failed probe stops further probes
and reports a memory error. If memory was freed first, the script can still
look unfinished or appear to have thrown a non-Error value. A deliberate
null throw with less than 64 KiB available can look like exhaustion.
