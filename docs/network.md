# Network access of scripts and programs

By default neither the model's scripts nor the programs they start can reach anything over the network (programs, as
long as the sandbox is on). `allow.net` lists the hosts they may reach, and the same list holds for both:

* scripts call `tools.net.fetch`, a host function of ader;
* programs started by `tools.exec` get a proxy that ader runs for the call, and no other way out.

ader's own traffic is separate and not affected by any of this: requests to the model provider and to
[MCP servers](mcp.md) with a `url`. An MCP server that is a program reaches nothing outside the sandbox, whatever is
listed here. One with `sandbox = false` has your network, and this list does not hold for it.

## `allow.net`

```toml
# ~/.config/ader/ader.toml
[allow]
net = ["docs.rs", "*.crates.io", "registry.example.com:8443", "127.0.0.1:8080"]
```

| Entry | Allows |
|---|---|
| `docs.rs` | this host on ports 443 and 80, not its subdomains |
| `docs.rs:8443` | this host on this port only |
| `*.crates.io` | every name below `crates.io` at any depth (`static.crates.io`), not `crates.io` itself |
| `127.0.0.1:8080`, `[::1]:8080` | an address, only if it is listed literally; no wildcard covers one |

* Names are brought to one spelling before anything is compared: lower case, no trailing dot,
  international names in their `xn--` form (`Bücher.example` and `xn--bcher-kva.example` are the same).
  An entry that is not a host (a URL, a path, `*` alone, a number that some programs read as an
  address, such as `0x7f.1`) is a configuration error with its line.
* **The global file decides.** A project's `ader.toml` may list only hosts and ports inside the
  global list, and it cannot open the network when the global file has no list: a cloned repository
  could otherwise have data sent to a host of its choice.
* `net = []` in a project closes the network for its scripts, and for programs only where a sandbox confines
  them. With `[sandbox] backend = "off"` nothing does: `exec` is then refused only when the global list names hosts.
  With an empty or missing global list, programs reach the whole network, whatever the project's list says
  (see [Backends](#backends)).

## `tools.net.fetch`

```js
const r = await tools.net.fetch({ url: "https://docs.rs/ureq/latest/ureq/" });
return [r.status, r.headers["content-type"], r.body.length];
```

`{ url, method?, headers?, body? }` returns `{ status, url, headers, body, truncated }`. The function is
declared to the model only when `allow.net` has an entry.

* `http` and `https` URLs. Methods `GET` (default), `HEAD`, `POST`, `PUT`, `PATCH`, `DELETE`, `OPTIONS`.
* Every HTTP status is a result, not an error. Header names are lower case, repeated headers are
  joined with `, `.
* The body is complete UTF-8 text or the call fails: a body that breaks off, is compressed, is not
  UTF-8 or is larger than 32 MiB is an error, with `status` where the text cannot be read. One case cannot be
  told: a server that announces no length ends its body by closing the connection, so a cut-off body
  looks like a whole one. The result then has `length_unknown: true`.
* A body above `hooks.truncate_kb` is cut as the output of `exec` is: `truncated: true`, `omitted_bytes`
  and `full_output`, the project-relative path of the whole text. All results of a task that are kept this way
  share 256 MiB. When a body no longer fits there, the call fails (`net.full_output`) instead of
  returning only its start.
* `url` is the address that answered: the one that was asked for, or where the redirects led.
* At most 10 redirects are followed. Each hop is a new request with all the checks below. `authorization` and
  `cookie` are not sent on to another scheme, host or port.
* Headers that belong to the connection (`host`, `content-length`, `connection`, `accept-encoding`, `proxy-*`
  and the like) cannot be set.
* The script's deadline and a cancel end the request.

### What is refused

A refusal is a `Violation` that names the rule and the host:

| `rule` | When |
|---|---|
| `allow.net` | The host is not listed for this port. |
| `allow.net` | The name is listed but resolves to an address that is not public (loopback, private, link-local, shared, multicast, documentation, also when wrapped in IPv6) and that address is not itself listed for the port. One such address among several is enough. The connection is made to the addresses that were checked, never to the name again. |
| `credential` | The URL (host included), a header or the body contains one of ader's credentials (every value it masks in its output), as it is, percent-encoded or in a Base64 `Basic` header. Nothing is sent. |
| `net.body` (kind `budget`) | The body is larger than 32 MiB. |
| `net.full_output` (kind `budget`) | The body is too long for a result and the task's space for full results is used up. The request was made: `status` is that of the answer. A larger `hooks.truncate_kb` lets longer bodies fit in a result. |
| `net.lookups` (kind `budget`) | 16 name lookups are open without an answer (see [Known limits](#known-limits)). |

To reach a development server by name, list both: `net = ["localhost:3000", "127.0.0.1:3000", "[::1]:3000"]`.

## Programs started by `tools.exec`

With an empty `allow.net` a program in the sandbox reaches nothing outside of it. Under bubblewrap it can still start a
server and connect to it, [within one call](sandbox.md#tests-that-start-a-local-server). Under Landlock it gets no network
socket. With `[sandbox] backend = "off"` it is not confined and has the whole network, unless the global list names
hosts: then `exec` is refused.

With entries, the program's own network, which has only a loopback interface, also holds ader's proxy at
`http://127.0.0.1:3128`. `HTTP_PROXY`, `HTTPS_PROXY`, `http_proxy` and `https_proxy` name it. `NO_PROXY` and `no_proxy`
are `localhost,127.0.0.1,::1,[::1]`, so that a program finds the servers it started itself. If `allow.net` lists
`localhost`, a name below it or a loopback address, they are [empty](#a-server-on-your-machine). The proxy

* passes on plain `http://` requests and `CONNECT host:port`, to listed hosts, with the same check of
  the resolved addresses as `net.fetch`; anything else gets `403` with the reason in its body, and the result of
  `exec` names it in `net_refused` (at most 20 hosts);
* resolves the names itself: the program has no DNS. With too many lookups open it answers `503`, which is
  not in `net_refused`;
* takes the host from the request line, never from the `Host` header, and serves one request per
  connection, so that a second one cannot reach another host;
* refuses a request that contains one of ader's credentials, as far as it can see one (not inside a tunnel);
* starts with the call and ends with it, connections included.

Direct connections to anything outside the call, UDP, DNS, raw sockets and the loopback of the machine are out of
reach. This does not depend on the program's cooperation: the namespace has no way out, and seccomp allows no sockets but TCP and
UNIX ones. The proxy's listening socket is opened inside the namespace by ader's helper before the program starts,
and passed out to ader, so only the programs of this call can connect to it.

### A server on your machine

A program reaches a server that runs on your machine only through the proxy, and only if you list it, for example
`net = ["127.0.0.1:3000"]`. `NO_PROXY` is then empty, because a program that asks `127.0.0.1` directly finds only what it
started itself. That has a price: programs that follow `HTTP_PROXY` now ask the proxy for their own servers on
`localhost`, too, and get a `403`. Tell them to connect directly, as in `curl --noproxy '*'`.

### Backends

Only bubblewrap can enforce this. **With a non-empty `allow.net`, `exec` is refused** with a `Violation` (rule
`sandbox`) before the program starts when

* `[sandbox] backend = "landlock"`: Landlock limits a connection's port but not its host, so a program could connect
  to the proxy's port of any machine;
* `backend = "auto"` and bubblewrap does not work here: there is no silent fallback to Landlock;
* `backend = "off"`: nothing limits the program. This also holds when the global file lists hosts and the
  project's list is empty. Without a list in the global file, `exec` with the sandbox off runs programs with the
  whole network.

`net.fetch` works in all of these cases.

### Cargo

To download public crates during a build, use bubblewrap and add the registry hosts to your global file.

```toml
[allow]
net = ["*.crates.io"]
```

Leave `CARGO_HOME` unset in `[sandbox.env]`. Cargo then writes to a temporary cache that lasts for
one call. A later build may download the same packages again.

If you [share your local Cargo cache](sandbox.md#cargo) instead, run `cargo fetch` outside ader.
That cache is read-only in the sandbox. Allowing a registry does not let Cargo save new packages there.

## Audit log

Every connection, of `net.fetch` (one per redirect hop) and of programs, is a line of its own in `.ader/audit.jsonl`
and a `host_call` event ([events.md](events.md)), with the function `@net`:

```json
{"time":"...","seq":7,"function":"@net","args":{"host":"static.crates.io","method":"CONNECT","port":443,"received_bytes":48210,"sent_bytes":1893,"status":200,"via":"exec"},"outcome":"ok","duration_ms":212,"result_bytes":4}
```

* `via` is `net.fetch` or `exec`. `status` is the server's answer; for `CONNECT` and for refusals it is the
  proxy's own; `null` when there was none.
* `sent_bytes` and `received_bytes` count bodies, and for `CONNECT` everything through the tunnel. A chunked body that
  passes the proxy counts as it was transferred, with its chunk sizes and trailers; `net.fetch` counts the
  content alone. For a `net.fetch` that failed, `sent_bytes` is the size of the body that was to be sent.
* A refused connection has `outcome: "violation"` and its `rule`, a failed one `outcome: "error"`. An exchange
  that is not complete when the call ends (no answer, a part of one, a cancel) is an `error` too, with the `status` and
  the bytes seen so far. What goes on in a tunnel cannot be seen: it is an `error` when the server breaks it off
  while the client is there, or when the program is killed (time limit, cancel, too much output) while it is
  open, and `ok` when the program ends. A server may reset the connection once the client has left; that is `ok`.
  A client that has only stopped writing and still waits for its answer looks the same until it receives something: a
  reset before that is `ok` too, one after it an `error`.
* A client of the proxy that sends something else than an HTTP request naming a host gets `400` and leaves no line.
* `result_bytes` says nothing for these lines.
* No path, query, header or body is written. The line of the `net.fetch` call itself holds `method`, `host` and
  `port`.

## Known limits

* **No TLS inspection.** In a `CONNECT` tunnel ader sees only the host and port that were asked for. A
  listed host that serves many sites or accounts (a CDN, an object store, a code forge) can be used to reach any of them,
  and neither the name in the TLS handshake nor a credential inside the tunnel is looked at.
* A listed host is trusted with whatever is sent to it: a script can read project files and send them there. List hosts
  you would give the project to.
* A credential is looked for as described above, not in every possible encoding. In a plain HTTP request of a
  program, one that is split between two chunks of a chunked body is not found.
* `net.fetch` connects directly: it does not use a proxy of your own (`HTTPS_PROXY` in ader's environment),
  and trusts the Mozilla root certificates only, not certificates installed on the machine. The proxy for
  programs also connects directly.
* `net.fetch` returns text only, and downloads are held in memory.
* Programs that ignore the proxy variables reach no listed host. That includes `ssh`, `git` over SSH and Node.js without its own
  proxy setting; `git` over HTTPS, `curl`, `cargo`, `npm` and `pip` use them.
* The proxy speaks HTTP/1.x and does not pass on protocol upgrades (WebSockets) on plain `http://`; they work
  inside a `CONNECT` tunnel.
* Names are resolved by the system's resolver, so `/etc/hosts` and the search domains of the machine apply. The result
  is checked like any other.
* The system's resolver cannot be interrupted. A deadline or a cancel ends the call at once, but a lookup without an answer
  keeps a thread and a socket of ader until the resolver gives up, often after 5 to 30 seconds. At most 16 lookups
  are open at a time in one ader process, for `net.fetch` and programs together; calls for the same name and port
  share one. A call that would need another fails at once with `net.lookups`. A program that connects to more
  than 16 different hosts at the same moment can run into this too.
* International names with symbols or emoji must be listed in their `xn--` form.
