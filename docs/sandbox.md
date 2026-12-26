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
  `HEAD`, `commondir`, `gitdir`), also through hard links, symlinks and renames. The global
  configuration (the file named in [config.md](config.md) and the directory it lives in) is
  protected the same way wherever the project is and whatever `allow.write` says, also when the
  project reaches it through a symlink. The git settings of repositories outside every write root
  are not read (a sibling repository's `hooksPath` into a write root protects nothing; see
  [Known limits](#known-limits));
* reading anything but the `[allow] read` paths and the system files programs need to run
  (this includes other processes' `/proc/<pid>/environ` and `mem`, `~/.ssh`, `~/.config`);
* seeing ader's environment (API key) or inheriting `PATH` with relative or project entries;
* using the network (all of it, for now), which includes any daemon that is reachable through a
  UNIX socket (Docker's, an ssh-agent): bubblewrap does not mount those, and native Landlock
  scopes them from ABI 9 on and, below it, refuses to create UNIX sockets at all (see the table
  and the known limits);
* attacking the confinement itself: `ptrace`, `mount`, new namespaces, `bpf`, kernel modules;
* outliving the call, for example through `setsid`;
* reaching the user's terminal. Programs never have the user's terminal, in any backend, `off` included:
  they run in a session without one, so `/dev/tty` cannot be opened.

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
`unsafe` and no `pre_exec`. The workspace has no second binary, so `cargo run -- --version` works.
* **supervise** first starts a session of its own (`setsid`), so its pid is also the process group that ader
  kills as a last resort. It is a child subreaper (`PR_SET_CHILD_SUBREAPER`) with a death signal tied to ader
  (`PR_SET_PDEATHSIG`; failing to register either is an error, not ignored). It finds
  descendants through `/proc/<pid>/stat` and SIGKILLs them until none is left, for at most 8 s.
  That walk is **reported, not best effort**: an unreadable or empty `/proc`, a signal that
  could not be sent, or a descendant still running after the patience make the call fail with
  "cleanup is incomplete", naming each survivor with its state, parent pid and start time.
  A task that the kernel is already ending (`PF_EXITING`, or SIGKILL pending) never runs user
  code again and counts as gone, even if a namespace teardown keeps it in the kernel for a
  while on a loaded host; zombies count as dead. The failure goes to a **status file** next to
  the job description (`status`), not to stderr, where the program's own output could precede
  it; `exec` reads that file after every call. After SIGTERM ader waits up to 12 s for the
  supervisor to exit or report that all children were reaped, longer than its cleanup patience.
  the helper, a host error for `exec`). Zombies count as dead.
* **apply** sets `no_new_privs`, applies Landlock (native backend) and the seccomp filters, then
  `exec`s the program with a cleared environment, the job's variables and the job's working
  directory.
* The job (paths, environment, program) is a JSON file in the call's private directory, written
  by ader and removed after the call. Paths are stored as hex of their bytes (`Os`), so a file
  name that is not UTF-8 survives.

### Descendants cannot outlive the call

* **bwrap**: the program runs in its own PID namespace; when its first process ends or is
  killed, the kernel kills every process in it. This is a guarantee, not a search.
* **native**: with a delegated cgroup v2 (a writable subtree, as under systemd user sessions
  with `Delegate=yes`) the supervisor puts the program in a fresh cgroup and ends the call with
  `cgroup.kill`, which cannot be escaped by `setsid` or a double fork. **This path is written
  but not verified here**: the test host has no cgroup delegation (the cgroup is root-owned).
  Without delegation, the subreaper walk above is used.
* Test: `double_forked_setsid_and_nohup_descendants_are_gone_when_the_call_returns` starts four
  detached `sleep`s with distinct arguments and scans `/proc/*/cmdline` afterwards, on both
  backends. A marker file would prove nothing under staging.

## Backends

`[sandbox] backend = "auto" | "landlock" | "bwrap" | "off"` (default `auto`),
`bwrap_path = "/absolute/path"` (optional).

Both keys take part in the config layering of [config.md](config.md): a project `ader.toml` may
not weaken `backend` (no `off` over an enforcing global value, no switch away from a global
`landlock` or `bwrap`), and `bwrap_path` is accepted from the global file only.

| | native (`landlock`) | `bwrap` (staging) |
|---|---|---|
| file system | Landlock ruleset, ABI 3 required | empty mount namespace built by bubblewrap; the project is an overlay whose changes land in a staging directory and are applied after the call |
| network | seccomp (no non-`AF_UNIX` sockets, and below Landlock ABI 9 no `socket(AF_UNIX)` either); Landlock TCP (ABI 4+) | `--unshare-net` plus the same seccomp filter |
| processes | not isolated; Landlock signal scope (ABI 6+) | own PID namespace: nothing outside is visible, all die with the first process |
| `/proc` | only a few harmless files and the program's own `/proc/<pid>` | a private `/proc` of the PID namespace |
| pathname UNIX sockets | Landlock denies `connect` to them with ABI 9+; below it seccomp refuses `socket(AF_UNIX)` (`socketpair` stays allowed) | not mounted, unreachable |
| protected paths | split write grants, detection after the call | validated before anything is applied |
| write without read | enforced (write-only grants) | not possible: refused |
| seccomp | yes | yes (applied by the inner helper) |

**`auto` prefers bubblewrap with staging, then native Landlock.** This deviates from the issue
text ("Landlock primary") on purpose: Landlock and mount grants are additive, so the only way to
keep `.git/`, `ader.toml` and friends unwritable inside a writable project with Landlock is to
not grant their parents, which has the costs listed below (no new entries in a directory that
holds a protected entry, and names that can still be created). Staging has none of them: the
program sees a writable copy-on-write view of the project, and ader validates the result.
Native is used when bubblewrap does not work (for example Ubuntu 24.04 with AppArmor blocking
unprivileged user namespaces, which is likely on GitHub's `ubuntu-latest`) or when the config
needs something staging cannot do (write without read).

A backend is chosen by *running it once* (a few milliseconds, cached): "works here" includes a
helper that can start, user namespaces that are allowed, overlayfs in a user namespace and
AppArmor policies that let `bwrap` run.

**Mandatory isolation properties.** A backend is only selected if it gives all of: writes only
in the allowed roots (no truncate or link escape), no network, no access to other processes'
files, seccomp, a cleaned environment. For native this means Landlock **ABI >= 3**
(truncate, refer); an older ABI is refused, not weakened, and then bubblewrap or a refusal
follows. ABI 4, 6 and 9 add network, signal and UNIX-socket scoping on top, best effort.

**Fail closed.** If no backend works, `exec` is refused with a `Violation` (`rule: "sandbox"`)
that says why each candidate failed. `backend = "off"` is the only way to run programs
unconfined: it is a user decision in `ader.toml`, ader warns at the start of every task that can
run programs (`SessionError` event), and everything in this document does not apply, except that programs
have no terminal: the helper starts a session (`ader __start <program> ...`) and then becomes the program.
Nothing stops an unconfined program from opening the terminal by its device name, if it knows it
(see [repl.md](repl.md)).

### Where bubblewrap comes from

Never from the `PATH` of the process or the project. The candidates are `[sandbox] bwrap_path`
(absolute; the only one when set) and only the global `ader.toml` may set it; a project file that does is a configuration error, then `/usr/bin/bwrap`, `/usr/local/bin/bwrap`,
`/run/current-system/sw/bin/bwrap`, `/nix/var/nix/profiles/default/bin/bwrap`, then the path
compiled in through the `ADER_BWRAP_PATH` build variable (the Nix dev shell of `flake.nix` sets it on Linux, so `auto` picks staging in `nix develop`). A candidate is
refused when it is relative, resolves into the project, is not a regular executable, is **setuid
or setgid** (refused, not allowed: a setuid bubblewrap runs with a privilege the sandbox cannot
reason about; unprivileged user namespaces are required), is owned by somebody but root or the
user, is group/other-writable, or has an ancestor directory that others can write (a sticky
root-owned directory such as `/nix/store` is fine). Tests: `a_bwrap_on_path_is_never_run` and
the `validate_bwrap` unit tests.

### Minimum kernel and features

| feature | needs |
|---|---|
| native backend | Linux 6.2, Landlock ABI 3 enabled (`landlock` in the active LSM list) |
| TCP bind/connect denied by Landlock | ABI 4 (6.7), best effort on top of seccomp |
| signal and abstract-socket scope | ABI 6 (6.12), best effort |
| pathname UNIX socket connect denied | ABI 9, best effort |
| `bwrap` backend | a bubblewrap with `--overlay` (tested: 0.13.1; an older one fails the start-up probe and is not used), unprivileged user namespaces, overlayfs usable in a user namespace (Linux 5.11+) |
| seccomp filters | x86_64, aarch64 or riscv64 |

Other architectures have no backend, so `exec` is refused there unless `backend = "off"`. On
other operating systems the `ader-sandbox` crate compiles and reports "unsupported platform";
`exec` is refused the same way. Only the Linux build was run; the Darwin build was checked by
evaluating the dev shell (`nix eval .#devShells.aarch64-darwin.default.drvPath`, bubblewrap is
only added on Linux) and by compiling the workspace with the Linux modules cfg'd out. It was not
built for a real Darwin target.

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
`AF_UNIX`, and, on the native backend when Landlock enforces an ABI below 9 (it cannot scope
UNIX sockets there), `socket(AF_UNIX, ...)` as well (`socketpair` stays: it has no name and
connects nothing outside the program's own processes, and build tools use it); `ptrace`, `process_vm_*`, `pidfd_getfd`, `kcmp`; `mount`, `umount2`, `pivot_root`,
`chroot` and the new mount API; `unshare`, `setns` and `clone` with a namespace flag;
`init_module`, `finit_module`, `delete_module`, `kexec_*`; `add_key`, `request_key`, `keyctl`;
`bpf`, `perf_event_open`, `userfaultfd`; `open_by_handle_at`, `name_to_handle_at`; `swapon`,
`swapoff`, `reboot`, `acct`, `quotactl`, `vhangup`. Answered with `ENOSYS`: `clone3` (its flags
cannot be inspected, libraries fall back to `clone`) and `io_uring_*`. On x86-64 every syscall
number with bit 30 set (the x32 ABI, which shares the native architecture tag) is answered with
`EPERM` as well, so a denied call cannot be reached under its x32 number. Everything else is
allowed, so git, cargo, rg and bun run.

**Network**: none. The job carries `net: "none"`. For the proxy of #14 the job gets a mode with
a port: Landlock then allows `ConnectTcp` to that one port, seccomp lets `AF_INET` sockets
through, and the helper hands the proxy address to the program in its environment. Nothing in
the chain assumes that there is no network except the one seccomp rule and the one Landlock
handled right.

## Protected paths inside a writable project

The protected set is the one `tools.fs.*` uses: the names `.git`, `.ader`, `ader.toml`,
`commondir`, `gitdir`, `HEAD` (ASCII case ignored) at any depth, a directory that directly
contains an entry named `HEAD`, the hooks directories and included config files that the git
configuration names (`gitconfig.rs`).

### bwrap: staging

1. Each write root is mounted as an overlay: lower = the project, upper and work directories in
   a private directory **outside** the project (below `$XDG_CACHE_HOME/ader/stage/`, or
   `~/.cache/ader/stage`, or `<temp>/ader-stage-<uid>`), mode 0700. For every backend the
   directory is created if missing, refused if it is a symbolic link or belongs to another
   user, and only then set to 0700 through the checked descriptor. Existing protected paths inside the
   write roots are bound read-only over the overlay, so `git status` and friends see them but
   cannot change them. Nothing outside the write roots is mounted again: staging shows no more
   than `allow.read` (a `.git/config` outside the read paths does not exist for the program). A
   write root that does not exist is not staged (the call is refused, `auto` falls back to
   native): ader never creates one in the live project before the changes are validated.
2. After the program exits, ader walks the upper directory: new and changed files, directories,
   symlinks, whiteouts (deletions: a character device 0:0, or an empty file with the xattr
   `user.overlay.whiteout`) and opaque directories (`user.overlay.opaque` = `y`). A directory
   that is new or replaces something is one change that brings its **whole subtree** along. A
   batch with a `redirect` or `metacopy` xattr anywhere, a device file, a socket or a pipe is
   **rejected as a whole**, never guessed. Markers are read from the entry itself (a symlink is
   not judged by its target). A marker that cannot be read is an error that stops the call: only
   "no such attribute" and "attributes not supported here" (a file system without `user.*`
   attributes cannot hold markers) mean no marker. Large directories are listed with the
   cancel and deadline checks running.
3. **Every** change is checked against the whole policy: inside a write root, no protected
   name anywhere in the path (also inside a replaced subtree), no touch of git-config-named
   paths, no symlinked parent. Anything an existing directory loses by a removal, a replacement
   by a file or link, or an opaque replacement is searched for protected entries first; a
   directory that cannot be read counts as protected. Cancel and deadline are checked throughout.
4. **Two-phase apply** (`crates/tools/src/stage.rs`). *Prepare*: all new content is built in a
   private directory `.ader/tmp/apply-<id>/` of the project (or `<root>/.ader-apply-<id>` for a
   root outside it; roots that share a directory share one, created once), so on the project's
   own file system. Each path component is created with `mkdirat` and opened with `O_NOFOLLOW`:
   a symlinked `.ader` or `.ader/tmp` is refused, and the directory is then used only through
   its open descriptor. Every entry is created exclusively and without following links, and
   written files are `fsync`ed (an error aborts before the commit); mode and modification time are set through the open file
   descriptor (a read-only file is no obstacle), set-id bits are dropped, hard links made in the
   same call stay links. *Commit*: only renames. An original that is replaced or removed is
   moved aside into the same directory, not deleted; a journal records each step. Any error
   rolls everything back. Only after the whole batch succeeded are the moved-aside originals
   deleted (failing to do that is reported, see the known limits, and never undoes the commit).
   Directory mode changes, including that of a write root itself, are journaled with the complete
   original mode (set-id and sticky bits too) and come around the content: a directory that
   ends up read-only is made so after what is inside it is in place (deepest first), one that
   becomes fully accessible before it. New directories get their mode last. If rolling back itself fails, the
   error says so and names the directory that still holds the originals, which is then kept.
5. Cancel or a deadline before the commit starts: nothing was changed, the result says so. The
   clock is looked at while reading the upper directory, while checking, and while preparing
   (every 16 files, and every 16 MiB of a copied file, which is copied in 1 MiB chunks). The
   effective limit is the command's `timeout_s` or the script's deadline, whichever is first. The
   command's timeout yields a result with `timed_out: true` and `discarded_changes`; when the
   timeout hits while the changes are still being read, their number is unknown and
   `discarded_changes` is left out. A cancel or the script's limit ends the call with an error.
   Once the commit has started it is finished or rolled back, never abandoned.
6. A rejected, failed or cancelled batch is never silent: a `Violation` (rule `protected`) names
   the paths and says "NOT applied", or a host error says that nothing was changed (or what
   could not be restored). The staging directory is removed in every case.

A call's result carries `applied_changes` (when > 0). A call that timed out or hit the output
cap applies nothing and says `discarded_changes`. The call holds the project lock (below) from
start to the end of the apply.

**Overlay teardown.** Removing the last overlay mount can make Linux write back the whole
filesystem holding the staging directory, including data from other programs. The supervisor
uses bubblewrap's `--info-fd` and `--block-fd` to open the mount namespace before the program
starts. It keeps that descriptor until every child is reaped. Only after `wait` reports
`ECHILD` does it write the exit code to the private job lock file and close the output pipes.
This also applies after a timeout, output cap or cancellation. Once the supervisor reports
completion, ader can finish collecting output and validate the batch or discard it for a
stopped call. It removes staging while the empty supervisor closes the namespace. A separate
thread reaps that supervisor. Exiting ader does not wait for this thread.

If opening the namespace, reporting completion or starting the reaper fails, ader waits for
the supervisor as usual. On a busy disk that can take seconds. Setting `backend = "landlock"`
avoids overlay teardown. Applying changed files still includes their own `fsync` calls.

**Disk and stale jobs.** A call's staging directory holds every file the program wrote (and a
copy-up of every file it modified) until the call ends: it needs that much space on the file
system of `$XDG_CACHE_HOME`. A directory of an ader that was killed mid-call is reclaimed by the
next call (once per process): each job directory holds a `lock` file on which the owner keeps an
`flock`, so a directory is only removed when its lock is free (a pid alone could be reused). Only
what ader made is touched: the name must be exactly `call-<pid>-<n>-<nanos>`, the entry a real
directory of this user, and `lock` a regular file of this user (opened without following links
and without blocking, so a FIFO named `lock` is no obstacle). A job directory is built as
`new-<id>`, locked, and only then renamed to `call-<id>`, so another ader never sees an unlocked
`lock` in a `call-` directory.
A missing lock or any inspection error means "not proven" and nothing is deleted, however old. `apply-<id>` directories in `.ader/tmp/` are
never removed automatically: after a crash in the middle of a commit they may hold the only copy
of an original.

Consequences: a program that creates `sub/.git` or `sub/HEAD` anywhere gets nothing applied;
`git init` in a subdirectory is refused too; `mkdir .git2` (not protected) and `cargo build`
into a missing `target/` work. The cost is proportional to what changed, not to project size
(measured below). The read-only re-bind scan is bounded (100,000 entries); past it the walk of
step 3 still validates every change, so that bound only affects what a program sees as
read-only, not what it can persist.

### native: split grants, with fail-closed scan and detection afterwards

Landlock grants are additive, so a protected entry cannot be carved out of a writable directory:
the writable directory is not granted; each write root becomes the smallest list of paths that
covers it minus the protected ones (`crates/tools/src/sandbox.rs`).

* The scan has **no depth limit**. It has an entry budget (1,000,000). If the budget is used up
  or a directory cannot be read, the call is **refused** with `Violation` rule `sandbox`; a
  subtree that was not examined is never granted.
* **Hard links.** Landlock cannot tell a file from its other names, so a regular file inside
  a write root, or a file that is a write root by itself (`allow.write = ["a"]`), with more links than the scan finds inside the write roots (a link to a file
  outside them, or inside `.git`) would let a program change that other file. The native
  backend **refuses to run** then (a `Violation`, rule `sandbox`, naming the file), also when the
  scan is incomplete. Links cannot be enumerated cheaply, so the rule is: `nlink > 1` is refused unless
  the scan found every link inside the write roots. An entry whose type or link count cannot be
  read (a directory without search permission, say) makes the scan incomplete and is refused,
  never skipped. Bubblewrap staging copies instead of linking
  and is not affected: committing a staged regular file renames a new file over the path, never
  writing through the old inode, so other names of it keep their content. Bubblewrap cannot stage
  a lone file, so `auto` uses the native backend for such a write root, and this refusal applies.
* **Metadata operations are not mediated.** Landlock has no right for `chmod`, `chown` or
  `utime`: a program can change the mode or times of any file of the user that it can reach by
  path, including protected ones outside the write list. The native backend cannot protect
  against that. A policy that needs it must use bubblewrap (`backend = "bwrap"`); there is no
  config switch that makes native refuse, because every project has such files.
* **A program cannot create entries directly in a directory that holds a protected entry**,
  above all the project root: `touch new-file` in the root fails. When a program fails with a
  permission error the result has a `sandbox_hint` saying to create the directory once with
  `tools.fs.write` (for example `target/.keep`), which is not sandboxed.
* **Protected paths are searched too.** The scan starts from what git says about every write root, including repositories *above* it (a nested repo at `packages/app` with `core.hooksPath` inside a root `packages/app/work`), and a write root that is itself a protected path is not granted. The walk descends into git-configured directories only to find planted protected names (nothing there is granted), and the repeated walk keeps the names of the first.
* **Protected entries beside new ones (global config lookup).** Landlock refuses creating new entries directly in a directory next to protected entries (the lookup chain of the global config file): it can only deny a right for a whole directory. An explicitly granted descendant of a directory that is protected only for traversal stays writable on both backends; lookup integrity does not depend on it. This holds also when a larger grant encloses it (`["area", "area/transit/out"]`): the nested root is kept. Protection beats a nested grant: a nested root is dropped, as it was before it was kept, when something else is protected at it, above it or between it and the enclosing root (a git hooks directory that a repository beside it names, say); protected paths strictly below a kept root stay read-only. With bubblewrap a protected change that no read-only mount stops (a new `ader.toml`) is rejected when the staged changes are checked after the call, all or none, against everything the scan found protected; with Landlock the operation itself is refused (or, for a created protected name, removed after the call) and what the program did before it stays. With bubblewrap, a `mv` of a protected source can fail after the copy to a permitted destination was made (a move across the overlay is copy then remove); the source stays intact and a copy may be left at the destination.
* **A program can create a protected name** (`sub/.git`, `sub/ader.toml`) in a directory that
  has none, because Landlock cannot forbid a name. This is *detection after the fact*, and weaker
  than staging: after the call ader inspects the write roots exhaustively (not the grants: every
  directory, including those that hold a `HEAD`), removes **every** protected name that did not
  exist before and returns a `Violation` (rule `protected`) listing them. The inspection runs on
  every way a call can end: success, failure, timeout, output cap and cancel (the latter two
  silently, as the call returns its own error). Between creation and removal the program itself
  could have used them (a hook that it started in the same call). Use bubblewrap where that
  matters.
* **Permission changes do not hide planted names.** A program can create protected names and then
  `chmod 000`, `500` or `444` the directory that holds them, or a parent. Before the inspection ader
  gives the owner back read, write and search permission on directories inside the write roots that
  lack it (only directories owned by the running user, through descriptors opened without
  following symlinks), removes the names, and sets those directories back to the mode the program
  left, so nothing else changes. If the inspection or removal still cannot complete (a directory
  of another owner), the call fails with a `Violation` and is never reported as
  a success. After a cancel the call fails anyway, so a cleanup failure there is not reported.
* Search cost is paid on every call (see below). Symlinks are not granted; their targets follow
  the rules for the target. The scratch directory is the one writable place below `.ader`.

### Write does not imply read

Native grants write-only rights for `[allow] write` paths that are not in `[allow] read`: with
`read = ["src"]`, `write = ["out"]` a program can create files in `out/` but not read or list
them (`write_access_does_not_give_read_access`). The overlay of the staging backend shows the
lower files, so staging cannot do this: such a config selects native under `auto`, and is a
`Violation` ("without read access") when `backend = "bwrap"` is forced.

### Project lock

`exec` and `fs.write`/`fs.remove`/`fs.rename` hold one exclusive lock of the `ToolHost`
(`crates/tools/src/lock.rs`, `ProjectLock`: `shared()` for `fs.read`/`fs.list`, `exclusive()`
for the rest, waiting is cancel- and deadline-aware), from the policy check to the end of the
body, so a host-side edit cannot interleave with staging and its apply step. The lock is per
`ToolHost` in one process; another ader process or the user's editor is not excluded.

## Known limits

* Network is all-or-nothing until #14.
* **Git settings of repositories outside every write root are not read.** The scan and the check of
  staged changes use the git configuration of the repositories at or above a write root and inside
  it. A sibling repository outside all write roots whose `core.hooksPath` points into a write root
  (a repository `area/vendor` naming `area/transit/out` while only `area/transit/out` is granted) does
  not protect that directory. Known limit, to be followed up.
* Staging applies after the call: a program that needs to see its own outputs through another
  process of ader at the same time cannot. Changes are not visible to the project until the end.
* Native cannot hide other processes: `/proc` is closed, but a program can signal a process of
  the same user below ABI 6.
* Native: if the supervisor itself is killed, ader ends its process group, but a descendant with a session of
  its own survives.
* Below Landlock ABI 9, the
  native backend cannot scope pathname UNIX sockets, so seccomp refuses to create any UNIX
  socket: a program cannot reach the Docker daemon or an ssh-agent, which could write outside
  the allowlist on its behalf. The price: a program that needs a UNIX socket of its own (a build
  tool that talks to a local daemon it starts) fails there with `EPERM`; use the bubblewrap
  backend, or a newer kernel. `socketpair` works at every ABI. Above the bar the native backend
  allows the sockets and Landlock refuses `connect` to paths outside the grants.
* Resource limits (CPU, memory, disk, process count) are not part of this change (#16). A
  staged call that writes a lot fills the staging directory's file system.
* Staged files keep their holes: apply copies the data extents (`SEEK_DATA`/`SEEK_HOLE`) and
  sets the logical length, so a sparse file does not grow when it is applied. The overlay's own
  upper directory is the program's, and a file system that does not track holes reports one
  extent (the file is then copied whole).
* If ader cannot remove the directory with the replaced originals after a successful apply,
  the call still succeeds: the result's `sandbox_hint` says the changes were applied and names
  the directory that is left.
* The helper is the running executable, with `off` too. Replacing the ader binary during a run can break
  `exec`.
* cgroup-based cleanup of the native backend is implemented but **not verified** on any host
  used so far.
* GitHub `ubuntu-latest` was **not** tested. The tests skip with a printed reason when a
  backend does not work.

## Measured

On the NixOS host below, a release build (LTO off) ran `sh -c 'date +%s%3N'` under bubblewrap.
The benchmark alternated between `e321317` and the change for #40, 20 calls per build and
size, after a warm-up call. Before each timed call a separate process buffered the indicated
amount in one file on the same filesystem. Background writeback could start during that write.
These are elapsed milliseconds for the whole call, including startup, on a shared machine.

The timeout rows compare `d0f0fb8` (normal exits already handled) with the extension to
stopped calls. Each build ran `sleep 30` eight times per size with `timeout_s: 1`. The
separate writer started 750 ms into each call. The times include the one-second timeout.

| Command | Buffered MiB | Before median | Before max | After median | After max |
|---|---:|---:|---:|---:|---:|
| `date` | 0 | 37 | 145 | 17.5 | 83 |
| `date` | 64 | 285.5 | 2,551 | 29.5 | 674 |
| `date` | 256 | 1,023 | 5,027 | 17 | 410 |
| `date` | 1,024 | 4,013.5 | 8,440 | 18 | 4,735 |
| `sleep 30` (timeout) | 0 | 1,055.5 | 1,216 | 1,027.5 | 1,080 |
| `sleep 30` (timeout) | 256 | 5,380.5 | 6,497 | 1,026.5 | 2,533 |

At 1,024 MiB the time from the program's timestamp to the answer fell from a median of
4,003.5 ms to 7 ms (maximum 28 ms after the change). Disk contention can still delay startup.

On the host below (small fixtures, so these are overheads, not build benchmarks; the host was
loaded by other work, so expect noise of a factor of two), debug test
binaries, bubblewrap staging:

| | off | native | bwrap staging |
|---|---|---|---|
| `sh -c true` per call (300 files in `src`) | 2.9 ms | 24.9 ms | 29.0 ms |
| one file written per call | 3.0 ms | 25.8 ms | 38.0 ms |
| `git status` in a real repository | | 28 ms | 44 ms |
| fresh `cargo build --offline` (path dependency, no `target/`) | | | 333 ms |
| `npm ci --offline` (`file:` dependency, no `node_modules/`) | | | 263 ms |
| `bun install --frozen-lockfile` (same) | | | 56 ms |

Release binary: 6,010,088 bytes (before this work: 5,584,056); `ader --version`: about 1.1 ms
(was about 1.13 ms). The same cargo, npm and bun runs also work under staging with no
pre-created `target/` or `node_modules/`; the tests print the timings with `--nocapture`.

## Tested on

| host | kernel | Landlock ABI | bubblewrap | result |
|---|---|---|---|---|
| NixOS, x86_64, `uid 1000`, no cgroup delegation | 7.2.4 | 10 | 0.13.1 | native and `bwrap` both ran; `crates/cli/tests/sandbox.rs`, `sandbox_staging.rs` (with one ignored measurement), `sandbox_apply.rs` and the unit tests of `crates/tools/src/stage.rs`, `sandbox.rs`, `crates/sandbox` |
| GitHub `ubuntu-latest` | not verified | not verified | not installed by default | tests detect missing capabilities and report `SKIPPED` on stderr |

The tests live in the `ader` crate because the helper is the `ader` binary
(`env!("CARGO_BIN_EXE_ader")`).

### Testing another kernel or machine

```sh
cargo test -p ader --test sandbox --test sandbox_staging --test sandbox_apply --test sandbox_overlay -- --nocapture --test-threads=1
cargo test -p ader --test sandbox_staging -- --ignored --nocapture   # timings
```

Each test prints `backend Landlock` or `backend Bwrap` for the backends that work, and
`SKIPPED ...: <reason>` for those that do not. A machine where both are skipped has tested
nothing. `ADER_BWRAP=/path/to/bwrap` selects the bubblewrap of the tests (it is still
validated). `perl -e 'print syscall(444,0,0,1)'` prints the Landlock ABI on x86_64.
