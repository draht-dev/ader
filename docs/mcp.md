# MCP servers

ader is an MCP client. A server configured in `ader.toml` is a namespace for the model's scripts:
`tools.<name>.<tool>({ ... })`. Tools only: no resources, prompts, sampling, elicitation or OAuth.

```toml
allow.exec = ["docs-server"]

[mcp.docs]                         # a program, spoken to on stdin and stdout
command = ["docs-server", "--stdio"]
env = { DOCS_TOKEN = "$DOCS_TOKEN" }

[mcp.tracker]                      # a URL (Streamable HTTP)
url = "https://tracker.example/mcp"
headers = { Authorization = "Bearer $TRACKER_LOGIN" }
```

| Key | Meaning |
|---|---|
| `command` | program and arguments. The program is a bare name that must be in the effective `allow.exec` |
| `env` | variables for the program, on top of what `exec` gives a program |
| `url` | `https://` or `http://`, without user name, password or fragment |
| `headers` | sent with every request. `Authorization`, `Proxy-Authorization` and `Cookie` must hold a reference |
| `enabled` | `false` switches the server off; its variables are then not looked up |

A server has either `command` or `url`. Unknown keys and wrong types are errors with line and field.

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
permits; anything else ends ader with exit code 2 before anything is started or sent.

```toml
# ~/.config/ader/ader.toml
[mcp]
project_env = ["DOCS_TOKEN"]               # variables they may refer to
project_hosts = ["docs.example", "127.0.0.1:8080"]   # hosts they may use
```

- Without these keys a project's servers get no variable and no connection, loopback included. A host without a
  port stands for the scheme's default port.
- ader's own variables (`ANTHROPIC_API_KEY`, proxies and so on) can never be referred to from a project file.
- A reference is sent over `https://` only, except to loopback.
- A program runs only if it is in the effective `allow.exec` and the OS sandbox is on.
- A server of the global file cannot be redefined, also not by a name that gives the same identifier; `enabled =
  false` switches it off.

## In a script

The prompt names the configured namespaces and nothing else, so it stays the same whatever a server
answers. No server is started or contacted until a script asks: `api("docs")`, a search, or a call such as
`tools.docs.search({ ... })`.

Names that are no JavaScript identifiers follow the catalog's rules: `dev-docs` is `tools.dev_docs`, and
a clash gets `_2`. A server called `fs`, `exec`, `net` or `code` is always `tools.fs_2` and so on, because ader has
functions of these names.

A call returns `{ text, structured?, other? }`: all text blocks joined by a line end, the structured content
(typed by the tool's output schema), and every other content block as it came. A long `text` is cut like the output
of `exec`; `omitted_bytes` and `full_output` then say what is missing and where it is.

| Error | When | Fields |
|---|---|---|
| `McpToolError` | the tool reports a failure (`isError`); the message is its text | `server`, `tool`, `structured?`, `other?` |
| `McpError` | the server gave no usable answer | `server`, `kind`, `code?`, `data?`, `status?` |
| `Violation` | the program is not in `allow.exec`, or it changed something it must not | as for `exec` |

`kind` is `timeout`, `cancelled`, `crashed`, `network`, `http`, `protocol` or `rpc` (the server answered with a
JSON-RPC error). A failed call is not repeated by ader, because it may have had an effect.

A call may take as long as its script (`budget.script_s`). Starting a server and listing its tools may
take 20 seconds each. A message may have 16 MiB, a server 2000 tools.

## Servers that are programs

They run like a program of `tools.exec`: in the same OS sandbox ([sandbox.md](sandbox.md)), in the project root,
with the same environment plus `env`. In particular they have **no network and a private home directory**, so
`npx -y some-server` cannot download anything: install the server first and name its program. The hosts in
`allow.net` are for `exec` and `tools.net.fetch`, not for servers. The command patterns of
[`hooks.deny`](budgets.md#commands) apply to `command`, and every start counts for `budget.exec_max`.

They may change the project where `exec` may, so their calls hold the project lock for writing and take turns
with `fs` and `exec`. Changes are applied or refused as a whole after each call. For that the program has to
end, so:

- with bubblewrap a server runs on until a call changes the project; then it is ended and started again
  for the next call. It is also started again after ader changed the project, because it would see old files;
- with Landlock it is ended after every call, because changes can be checked only then;
- without a sandbox it runs on.

What a server keeps only in memory is lost when it is started again. Files edited outside of ader during a task
may not be seen by a server that runs on under bubblewrap. After a timeout, a cancel or a crash the
program is ended, its changes of that call are dropped (bubblewrap), and the next call starts it again.

All servers end with the task, together with the programs they started. In the [line mode](repl.md) and in rpc mode
every prompt is a task, so the next one starts them again. With the sandbox `off`, other programs of the same user
can read a server's environment, as they can that of any other process.

## Protocol

ader speaks revision 2026-07-28 (no handshake; every request carries its metadata) and falls back to
`initialize` (2025-11-25, 2025-06-18, 2025-03-26, 2024-11-05) when a server does not know
`server/discover`. A program that does not answer that request within 5 seconds is taken for an older one.
Arguments marked with `x-mcp-header` are repeated in headers. A tool whose definition breaks the rules is left out,
and the namespace says so.

Not supported: the HTTP+SSE transport of 2024-11-05, resuming an event stream that broke off, answering requests of a
server over HTTP (over stdio, `ping` is answered and everything else declined), and listing the tools
again after `HeaderMismatch` or `tools/list_changed`; tools are listed once per task.

Whatever a server says about its tools (`readOnlyHint` and other annotations) is not relied on.
