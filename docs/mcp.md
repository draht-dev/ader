# MCP servers

ader is an MCP client. A server configured in `ader.toml` is a namespace for the model's scripts:
`tools.<name>.<tool>({ ... })`. Tools only: no resources, prompts, sampling, elicitation or OAuth.

```toml
[mcp.docs]                         # a program, spoken to on stdin and stdout
command = ["docs-server", "--stdio"]
env = { DOCS_TOKEN = "$DOCS_TOKEN" }

[mcp.tracker]                      # a URL (Streamable HTTP)
url = "https://tracker.example/mcp"
headers = { Authorization = "Bearer $TRACKER_LOGIN" }
```

| Key | Meaning |
|---|---|
| `command` | program and arguments. The program is a bare name, looked up where `exec` looks |
| `env` | variables for the program, on top of what `exec` gives a program |
| `url` | `https://` or `http://`, without user name, password or fragment |
| `headers` | sent with every request. `Authorization`, `Proxy-Authorization` and `Cookie` must hold a reference |
| `enabled` | `false` switches the server off; its variables are then not looked up |
| `sandbox` | `false` runs the program [outside the sandbox](#outside-the-sandbox). Global file only, and only with `command` |

A server has either `command` or `url`, and a name of at most 64 characters. Unknown keys and wrong types are
errors with line and field.

A server in your [global file](config.md) needs no entry in `allow.exec`: that list says what scripts may start,
and naming the command there is permission enough. So the server also works in a project with a list of its own.

## Install a server from npm

Install the server once outside ader so it can run without a network. This example uses a separate directory
for the server and its dependencies. Run these commands in your shell. Keep the `PATH` setting in the shell
where you start ader.

```sh
npm install --ignore-scripts --prefix "$HOME/.local/share/ader-mcp" @modelcontextprotocol/server-everything
export PATH="$HOME/.local/share/ader-mcp/node_modules/.bin:$PATH"
```

Add these lines to your [global file](config.md), usually `~/.config/ader/ader.toml`. If you already have
a `[sandbox]` table, add the path to its `read` list.

```toml
[sandbox]
read = ["~/.local/share/ader-mcp/node_modules"]

[mcp.everything]
command = ["mcp-server-everything"]
```

List the **whole `node_modules` directory**. If you list only the executable or its package, Node can fail
with `ERR_MODULE_NOT_FOUND` because other packages sit beside it. All sandboxed programs can read that
directory. If Node itself lives in your home directory, [allow its files too](sandbox.md#toolchains-and-package-caches-in-the-home-directory).

A script can now call `await tools.everything.echo({message: "hello"})`. To download the server with
`npx -y` instead, see [outside the sandbox](#outside-the-sandbox).

## Secrets

Values of `env` and `headers` refer to environment variables: `$NAME` or `${NAME}`; `$$` is a dollar
sign. ader looks them up once at the start, before anything runs or is sent. An unset or empty variable
ends ader with exit code 1 and the line that names it. References are not possible in `command` or `url`,
which show up in process lists and logs.

A program in the sandbox gets the values through a file that only the user can read, in ader's cache directory.
It is deleted as soon as the program answers. If ader is killed before that, the next run that starts a program
deletes it.

Every value is masked as `[redacted]` in tool results, errors, requests to the model, the audit log, the
session log, spilled files and on the terminal, also when the server repeats it. A value shorter than 16 bytes
cannot be masked without damaging ordinary text, so a reference to one is refused; write a value that is no
secret directly into the file. What a server derives from a secret (its Base64 form, a hash) is not
recognised.

Redirects are not followed, so the headers go only to the configured URL. Servers behind a URL are reached
through the proxy the environment names, like the model provider (`NO_PROXY` exempts hosts).

## Servers of a project file

A cloned repository is not trusted. Its `ader.toml` may define servers only within what the global file
permits. Except for `allow.exec`, anything else ends ader with exit code 2 before anything is started or sent.

```toml
# ~/.config/ader/ader.toml
[mcp]
project_env = ["DOCS_TOKEN"]               # variables they may refer to
project_hosts = ["docs.example", "127.0.0.1:8080"]   # hosts their `url` may name
```

- Without these keys a project's servers get no variable, and none may have a `url`, not even one on your own machine.
  A host without a port stands for the scheme's default port, one with a port for that port only. `project_hosts` does
  not concern a server that is a program: it [reaches nothing outside](#servers-that-are-programs) anyway.
- ader's own variables (`ANTHROPIC_API_KEY`, proxies and so on) can never be referred to from a project file.
- A reference is sent over `https://` only, except to loopback.
- The OS sandbox must be on for a program.
- The program must be in the effective `allow.exec`. This is checked when a script first uses the server, not at the
  start: the script gets a `Violation` with the rule `allow.exec`, nothing is started, and the task goes on.
- `sandbox` is refused, whatever its value.
- A server of the global file cannot be redefined; `enabled = false` under its name switches it off. Its name in
  scripts is safe too: the global file's servers are named first, and a project's server whose identifier is taken
  gets the first free number from `_2` on.
- `sandbox.backend = "off"` in a project file is refused unless you [allow it](config.md#settings-for-one-project). Your
  own servers then run without the sandbox in that project, too.

## In a script

The prompt names the configured namespaces and nothing else, so it stays the same whatever a server
answers. No server is started or contacted until a script asks: `api("docs")`, a search, or a call such as
`tools.docs.search({ ... })`.

Names that are no JavaScript identifiers follow the catalog's rules: `dev-docs` is `tools.dev_docs`, and
a clash gets the first free number from `_2` on. A server called `fs`, `exec`, `net` or `code` always gets one,
because ader has functions of these names: `fs` is `tools.fs_2`, or `tools.fs_3` in a project whose global file has a
server `fs_2`. So do tools called `then` or `toJSON`, which JavaScript would call by itself.

A server that offers no tools has an empty namespace. `await api("docs")` says so. The overview that `api()` gives
does not: it still lists the namespace in the script that asked the server, and leaves it out from the next one on.

A call returns `{ text, structured?, other? }`: all text blocks joined by a line end, the structured content
(typed by the tool's output schema), and every other content block as it came. A long `text` is cut like the output
of `exec`; `omitted_bytes` and `full_output` then say what is missing and where it is.

| Error | When | Fields |
|---|---|---|
| `McpToolError` | the tool reports a failure (`isError`); the message is its text | `server`, `tool`, `structured?`, `other?` |
| `McpError` | the server gave no usable answer | `server`, `kind`, `code?`, `data?`, `status?` |
| `Violation` | the program may not be started, or it changed something it must not | as for `exec` |

`kind` is `timeout`, `cancelled`, `crashed`, `network`, `http`, `protocol` or `rpc` (the server answered with a
JSON-RPC error). A failed call is not repeated by ader, because it may have had an effect, with one exception: if a
server behind a URL answers that the session has expired (HTTP 404), ader opens a new one and sends the call once
more. If `data` is too large
for a script, the other fields of that error are lost with it: a cut text of all of them is left in
`truncated_fields`.

A call may take as long as its script (`budget.script_s`). Starting a server may take 30 seconds and listing its
tools another 20, both within the time of the script. A message may have 16 MiB, a server 2000 tools.

A call that is cancelled, runs out of time or is left by a script that failed is given up at the server too. A program
is ended, before the model goes on; the next call starts it again. Behind a URL the connection is always closed,
which other calls do not notice. For a server that began with `initialize` that does not mean "stop", so ader also
sends it `notifications/cancelled`, on a best-effort basis: nobody waits for that message, and it is often lost when
ader itself ends right after, as with Ctrl+C in a run with `-p`. Either way the server may go on working.

## Servers that are programs

By default a server runs in the project root with the same [OS sandbox](sandbox.md) and environment as
`tools.exec`, plus `env`. It has a private home directory and **reaches nothing over the network**, even if
`allow.net` lists hosts. With bubblewrap it can start a server
[for itself](sandbox.md#tests-that-start-a-local-server).
The command patterns of [`hooks.deny`](budgets.md#commands) apply to `command`, and every start counts for
`budget.exec_max`.

Under Landlock a server cannot create files directly in the project root. If you see `EACCES` there, try
an existing writable subdirectory or [use bubblewrap](sandbox.md#where-bubblewrap-comes-from).

They may change the project where `exec` may, so their calls hold the project lock for writing and take turns
with `fs` and `exec`. With bubblewrap the changes of a call are applied or refused as a whole. If somebody else
[changed the same files meanwhile](sandbox.md#bwrap-staging), none is applied and the call ends with an error that
names them. With Landlock the program works in the project itself: if a call creates a protected path, that path is
[moved away](sandbox.md#names-that-ader-moved-away) and the call refused, but its other changes stay. Changes can be checked only when the program has ended, so:

- with bubblewrap a server runs on until a call changes the project; then it is ended and started again
  for the next call. It is also started again after ader changed the project, because it would see old files;
- with Landlock it is ended after every call. While `allow.net` lists hosts it does not start at all, like a program
  of `exec`, because Landlock cannot hold it to them: the call gets a `Violation` with the rule `sandbox`. It then needs
  bubblewrap or `sandbox = false`;
- with `sandbox.backend = "off"` it runs on. No sandbox holds it then: it has your home directory and the network, and
  its changes are not checked. If the global file lists hosts in `allow.net`, it does not start, even when the
  project's file empties the list: nothing here could hold it to that.

What a server keeps only in memory is lost when it is started again. Files edited outside of ader during a task
may not be seen by a server that runs on under bubblewrap. After a timeout, a cancel or a crash the
program is ended, and the next call starts it again. Bubblewrap drops its changes of that call; without it they stay.

All servers end with the task, together with the programs they started. In the [line mode](repl.md) and in rpc mode
every prompt is a task, so the next one starts them again. The line mode names the configured servers when it starts,
and marks programs that no sandbox holds.

### Outside the sandbox

To let `npx -y` download a server on first use, set `sandbox = false` for that server in the global file.
This also works for programs that need your home directory. Use this example **instead of** the
[installed server](#install-a-server-from-npm) above. Other programs keep their sandbox.

```toml
# ~/.config/ader/ader.toml
[mcp.everything]
command = ["npx", "-y", "@modelcontextprotocol/server-everything"]
sandbox = false
```

**Such a server runs with your rights.** It can read and change every file you can, and use the network. Nothing it
does is checked, staged or undone by ader, and `allow` does not apply to it. Only use it for a server you would
start yourself. `hooks.deny` and `budget.exec_max` still apply to its start, and it works on machines without a
working sandbox.

- It gets ader's environment without the variables that look private, plus `[sandbox.env]` and `env`. Entries of
  `PATH` that lie in the project are left out.
- It does **not** start in the project but in an empty directory of its own, which is deleted at the end. Programs
  like `npx`, `uvx` and `python -m` take code and settings from the directory they start in, and a cloned
  repository could have put some there. A server that is to work on files needs their absolute path in `command`.
- It keeps running for the whole task, and its calls do not wait for `fs` and `exec`.

It is ended in steps, so that it can clean up what it started (a browser, for example): its stdin is closed, after
250 ms its process group gets `SIGTERM`, and after another 200 ms `SIGKILL`. A program under
`sandbox.backend = "off"` is ended the same way, but starts in the project.

Without a sandbox, in either way, ader reaches only the process group of the server: a child that moves to a group of
its own can outlive it. Other programs of the same user can read the server's environment, as they can that of any
other process.

## Protocol

ader speaks revision 2026-07-28 (no handshake; every request carries its metadata) and falls back to
`initialize` (2025-11-25, 2025-06-18, 2025-03-26, 2024-11-05) when a server does not know
`server/discover`. A program that does not answer that request within 5 seconds is taken for an older one.
Arguments marked with `x-mcp-header` are repeated in headers. A tool whose definition breaks the rules is left out,
and the namespace says so.

Not supported: the HTTP+SSE transport of 2024-11-05, resuming an event stream that broke off, answering requests of a
server over HTTP (over stdio, `ping` is answered, one that comes between two calls with the next call, and
everything else declined), and listing the tools again
after `HeaderMismatch` or `tools/list_changed`; tools are listed once per task.

Whatever a server says about its tools (`readOnlyHint` and other annotations) is not relied on.
