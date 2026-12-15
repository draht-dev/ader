# OS sandbox for `exec`

Programs started by `tools.exec`, and everything they start, run inside an OS sandbox so that
the `ader.toml` rules hold against them and not only against `tools.fs.*`
(draht-dev/ader#13). Code: `crates/sandbox` (mechanism) and `crates/tools/src/sandbox.rs`
(what is granted).

## Threat model

The attacker is a program on `allow.exec`, driven by model-written scripts: it may be
buggy, confused by hostile file contents, or hostile. It runs as the user. The sandbox is meant
to stop it from:

* writing anywhere but the `[allow] write` paths, and inside them, the protected paths
  (`.git/`, `.ader/`, `ader.toml`, git hooks directories and included config files, entries named
  `HEAD`, `commondir`, `gitdir`), also through hard links, symlinks and renames;
* reading anything but the `[allow] read` paths and the system files programs need to run
  (this includes other processes' `/proc/<pid>/environ` and `mem`, `~/.ssh`, `~/.config`);
* seeing ader's environment (API key) or inheriting `PATH` with relative or project entries;
* using the network (all of it, for now);
* attacking the confinement itself: `ptrace`, `mount`, new namespaces, `bpf`, kernel modules;
* outliving the call, for example through `setsid`.

Out of scope: a kernel bug; a program that tricks the user outside ader; denial of service
(CPU, memory, disk: see #16); what the program *prints* (redaction is separate, and output that
is reshaped by a program, such as `rg -r`, is only partly covered; the read policy is what keeps
secrets out of reach in the first place); a network proxy (#14).

## Process chain

```
ader -> helper "supervise" -> [bwrap ->] helper "apply" -> program
```

The helper is the ader binary started again with a hidden first argument
(`ader __sandbox-run <job.json>`; `ader_sandbox::dispatch` is the first thing in `main`). No
`unsafe` and no `pre_exec`.

* **supervise** is a child subreaper (`PR_SET_CHILD_SUBREAPER`) with a death signal tied to ader.
  Every orphan of the program becomes its child, so when the program exits, or ader sends
  SIGTERM on timeout or cancel, it finds all descendants through `/proc/<pid>/stat` and
  SIGKILLs them until none are left. A `setsid` child is killed like any other.
* **apply** sets `no_new_privs`, applies Landlock (native backend) and the seccomp filters, then
  `exec`s the program with a cleared environment, the job's variables and the job's working
  directory. It is the process image that becomes the program, so its pid is the program's pid.
* The job (paths, environment, program) is a JSON file in the task's private directory under
  `.ader/tmp/`, written by ader and removed after the call. It is not argv: the grant lists can
  be long.

## Backends

`[sandbox] backend = "auto" | "landlock" | "bwrap" | "off"` (default `auto`).

| | native (`landlock`) | `bwrap` |
|---|---|---|
| file system | Landlock ruleset, ABI 3 required | empty mount namespace built by bubblewrap: only listed paths exist; the root is read-only |
| network | seccomp (no non-`AF_UNIX` sockets); Landlock TCP (ABI 4+) | `--unshare-net` plus the same seccomp filter |
| processes | not isolated; Landlock signal scope (ABI 6+) keeps signals inside | own PID namespace: nothing outside is visible, all die with the first process |
| `/proc` | only a few harmless files and the program's own `/proc/<pid>` | a private `/proc` of the PID namespace |
| pathname UNIX sockets (docker.sock, ssh-agent) | blocked with ABI 9+, reachable below it | not mounted, unreachable |
| seccomp | yes | yes (applied by the inner helper) |

`auto` tries Landlock first, then bubblewrap. A backend is chosen by *running it once* (a few
milliseconds, cached for the task), so "supported" means "works here", including a helper that
can start, unprivileged user namespaces that are allowed and AppArmor policies that let
`bwrap` run.

**Fail closed.** If no backend works, `exec` is refused with a `Violation` (`rule: "sandbox"`,
`kind: "policy"`) that says why each candidate failed and what to do. `backend = "off"` is the
only way to run programs unconfined: it is a user decision in `ader.toml`, ader prints a warning
at the start of every task that can run programs, and everything below does not apply. With
`off`, `exec` behaves as in M1 (environment minus names that look like secrets, no limits).

### Minimum kernel and features

| feature | needs |
|---|---|
| native backend | Linux 6.2, Landlock ABI 3 enabled (`landlock` in the active LSM list). ABI 2 and below are refused, not weakened: they cannot deny `truncate(2)`, so a program could empty a protected file |
| `refer` (a hard link or a rename may not carry a file out of a protected place) | ABI 2, part of the minimum |
| TCP bind/connect denied by Landlock | ABI 4 (6.7), best effort on top of seccomp |
| signal and abstract-socket scope | ABI 6 (6.12), best effort |
| pathname UNIX socket connect denied | ABI 9, best effort |
| `bwrap` backend | bubblewrap (tested: 0.13.1) with unprivileged user namespaces (`kernel.unprivileged_userns_clone`, not blocked by AppArmor as on Ubuntu 24.04 by default); for `--unshare-cgroup-try`, `--cap-drop`, `--remount-ro` |
| seccomp filters | x86_64, aarch64 or riscv64 |

Other architectures and other operating systems have no backend, so `exec` is refused there
unless `backend = "off"`.

## What is granted

**Read** (and execute): the `[allow] read` paths; the system directories `/usr`, `/bin`,
`/sbin`, `/lib*`, `/nix/store`, `/run/current-system/sw`; a list of files in `/etc` (`passwd`,
`group`, `nsswitch.conf`, `ld.so.cache`, `ssl`, `localtime`, ...; `crates/sandbox/src/lib.rs`);
the directories of `PATH`; `/sys/devices/system/cpu`. Not `/etc` as a whole, not `$HOME`.

**Write** (read, write, execute): the `[allow] write` paths minus the protected paths, a private
scratch directory per call (`HOME` and `TMPDIR`; deleted afterwards), and `/dev/null`,
`/dev/zero`, `/dev/full`, `/dev/random`, `/dev/urandom`, `/dev/tty`. With bubblewrap `/tmp` is a
private tmpfs.

**Environment**: nothing is inherited except `LANG`, `LC_*`, `TZ`. `PATH` is rebuilt from ader's
own `PATH` without empty, relative and project entries (the same list `allow.exec` is resolved
against); `HOME` and `TMPDIR` are the scratch directory; `TERM=dumb`. ader itself starts the
helper with an empty environment, so a secret does not even pass through it.

**seccomp** (deny-list, answers `EPERM`): `socket` and `socketpair` for every family but
`AF_UNIX`; `ptrace`, `process_vm_*`, `pidfd_getfd`, `kcmp`; `mount`, `umount2`, `pivot_root`,
`chroot` and the new mount API; `unshare`, `setns` and `clone` with a namespace flag;
`init_module`, `finit_module`, `delete_module`, `kexec_*`; `add_key`, `request_key`, `keyctl`;
`bpf`, `perf_event_open`, `userfaultfd`; `open_by_handle_at`, `name_to_handle_at`; `swapon`,
`swapoff`, `reboot`, `acct`, `quotactl`, `vhangup`. Answered with `ENOSYS`: `clone3` (its flags
cannot be inspected, libraries fall back to `clone`) and `io_uring_*`. Everything else is
allowed, so git, cargo, rg and bun run.

**Network**: none. The job carries `net: "none"`. For the proxy of #14 the job gets a mode with
a port: Landlock then allows `ConnectTcp` to that one port, seccomp lets `AF_INET` sockets
through, and the helper hands the proxy address to the program in its environment. Nothing in
the chain assumes that there is no network except the one seccomp rule and the one Landlock
handled right.

## Protected paths inside a writable project

Landlock and mount grants are additive: a writable directory makes everything below it
writable, and no rule can carve out `.git` again. So the protected entries are not excluded;
the writable directory is not granted. `crates/tools/src/sandbox.rs::writable` turns each write
root into the smallest list of paths that covers it minus the protected ones: a directory with
nothing protected below it is granted whole, one with a protected entry is replaced by its other
children, recursively. The protected set is the one `tools.fs.*` uses: the names `.git`,
`.ader`, `ader.toml`, `commondir`, `gitdir`, `HEAD` (ASCII case ignored) at any depth, a
directory that directly contains an entry named `HEAD` (treated like `.git`), the hooks
directories and included config files that the git configuration names (`gitconfig.rs`). The
project root is always split, so `ader.toml` cannot be created if it does not exist.

Both backends use the same list; with bubblewrap the project root is bound read-only and the list
is bound read-write on top.

Consequences, honestly:

* **A program cannot create, rename or remove entries directly in a directory that holds a
  protected entry**, above all the project root: `touch new-file` in the root fails, while
  `touch src/new-file`, `cargo build` into an existing `target/`, `bun test` and editing existing
  files work. `mkdir target` at the root fails; create it first with `tools.fs.write`
  (`target/.keep`), which is not sandboxed. Same for a nested repository: `vendor/lib/.git`
  makes `vendor/lib/` itself fixed.
* **Protected entries are searched three directory levels below each write root** (and at most
  200,000 entries per call). A nested `.git` deeper than that is not seen, and a program can
  *create* a nested `.git` or `ader.toml` in any directory that has none yet (for example
  `git init sub/`): Landlock cannot forbid creating a name. Once it exists it is protected from
  the next call on. Git run by the user in such a directory would honour that repository's
  config and hooks; the path rules for `tools.fs.*` do refuse that, the sandbox does not.
* Search cost is paid on every `exec` call (about 9 ms in total over `off` on the measured
  host; see below).
* Symbolic links inside the project are not granted themselves; what they point to is decided
  by the rules for the target.
* The scratch directory lives under `.ader/tmp/` and is writable although `.ader` is protected;
  that is the only exception.

## Known limits

* Network is all-or-nothing until #14.
* Landlock cannot hide other processes: `/proc` is closed, but a program can still signal a
  process of the same user whose pid it guesses, below ABI 6. Use the bubblewrap backend where
  that matters.
* Below Landlock ABI 9, pathname UNIX sockets that the user can open (docker, ssh-agent) are
  reachable from the native backend. seccomp cannot filter `connect` by path.
* Resource limits (CPU, memory, disk, process count) are not part of this change.
* The helper is the running executable, resolved when the host is created. Replacing the ader
  binary during a run can break `exec`.

## Tested on

| host | kernel | Landlock ABI | bubblewrap | result |
|---|---|---|---|---|
| NixOS, x86_64, user `uid 1000` | 7.2.4 | 10 | 0.13.1 | native and `bwrap` both run the whole suite (`crates/tools/tests/sandbox.rs`), 13 tests |
| GitHub `ubuntu-latest` | not verified | not verified | not installed by default | tests detect missing capabilities and report `SKIPPED` on stderr |

Other kernels have not been run. The test suite is written so that it needs no changes there.

### Testing another kernel or machine

```sh
cargo test -p ader-tools --test sandbox -- --nocapture --test-threads=1
```

Each test prints `backend Landlock` or `backend Bwrap` for the backends that work, and
`SKIPPED ...: <reason>` for those that do not (older kernel, `landlock` missing from
`/sys/kernel/security/lsm`, no `bwrap`, user namespaces blocked). Check the reason line: a
machine where both are skipped has tested nothing. `ADER_BWRAP=/path/to/bwrap` selects a
bubblewrap that is not on `PATH`. To check one backend alone, run the host with
`[sandbox] backend = "landlock"` or `"bwrap"`; a backend that does not work fails closed with the
reason. A VM per kernel works: `uname -r`, `perl -e 'print syscall(444,0,0,1)'` prints the
Landlock ABI (x86_64), then the command above.
