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
  project reaches it through a symlink. A repository elsewhere in the project or under
  `allow.read` can also name a protected path inside a write root
  (see [Git configuration](#git-configuration)). If the user [lets programs commit](#commits-by-programs), ader takes
  over what makes up a commit from `.git/` and refuses the rest;
* reading anything but the `[allow] read` paths, what the user lists in `sandbox.read`, and the system files programs need to run
  (this includes other processes' `/proc/<pid>/environ` and `mem`, `~/.ssh`, `~/.config`);
* seeing ader's environment (API key) or inheriting `PATH` with relative or project entries;
* using the network, except through ader's proxy to the hosts in `[allow] net` ([network.md](network.md)) and,
  under bubblewrap, to [servers it started itself](#tests-that-start-a-local-server); this includes any daemon that is reachable through a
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
secrets out of reach in the first place).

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
not weaken `backend` (no `off` unless the global file [has it](config.md#settings-for-one-project), no switch away from a global
`landlock` or `bwrap`), and `bwrap_path` is accepted from the global file only. The same goes for `read` and
`env` ([below](#toolchains-and-package-caches-in-the-home-directory)).

| | native (`landlock`) | `bwrap` (staging) |
|---|---|---|
| file system | Landlock ruleset, ABI 3 required | empty mount namespace built by bubblewrap; the project is an overlay whose changes land in a staging directory and are applied after the call |
| network | seccomp (no non-`AF_UNIX` sockets, and below Landlock ABI 9 no `socket(AF_UNIX)` either); Landlock TCP (ABI 4+) | `--unshare-net`: a network of its own with nothing but a loopback interface, so seccomp also lets TCP through; with `allow.net` entries it holds ader's proxy ([network.md](network.md)) |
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
unprivileged user namespaces, which is likely on GitHub's `ubuntu-latest`), when the config
needs something staging cannot do (write without read), or when most of the project belongs to
[another group](#files-of-another-group). ader then says so once, as a warning after the first
script that ran a program, with the reason why it did not use bubblewrap. With `backend = "landlock"` it says nothing.

A backend is chosen by *running it once* (a few milliseconds, cached): "works here" includes a
helper that can start, user namespaces that are allowed, overlayfs in a user namespace and
AppArmor policies that let `bwrap` run.

**Mandatory isolation properties.** A backend is only selected if it gives all of: writes only
in the allowed roots (no truncate or link escape), no way to the network but the proxy, no access to other processes'
files, seccomp, a cleaned environment. For native this means Landlock **ABI >= 3**
(truncate, refer); an older ABI is refused, not weakened, and then bubblewrap or a refusal
follows. ABI 4, 6 and 9 add network, signal and UNIX-socket scoping on top, best effort.

**Fail closed.** If no backend works, `exec` is refused with a `Violation` (`rule: "sandbox"`)
that says why each candidate failed. `backend = "off"` is the only way to run the programs of `exec`
unconfined: it is a user decision in `ader.toml`, ader warns at the start of every task that can
run programs, through `exec` or as MCP servers (`SessionError` event), and everything in this
document does not apply, except that programs
have no terminal: the helper starts a session (`ader __start <program> ...`) and then becomes the program.
Nothing stops an unconfined program from opening the terminal by its device name, if it knows it
(see [repl.md](repl.md)).

One [MCP server](mcp.md#outside-the-sandbox) can be taken out of the sandbox with `sandbox = false` in the global
file. It is started the same way, on every backend and also when none works, but in an empty directory of its own
instead of the project.

### Where bubblewrap comes from

If ader cannot find bubblewrap, check `bwrap_path` under `[sandbox]` in your
[global file](config.md), usually `~/.config/ader/ader.toml`. Use the absolute path to the
`bwrap` executable. When set, this is the only path ader tries. A project file cannot set it.

ader ignores `PATH`. By default it checks `/usr/bin/bwrap`, `/usr/local/bin/bwrap`,
`/run/current-system/sw/bin/bwrap`, `/nix/var/nix/profiles/default/bin/bwrap`, then the path
compiled in through the `ADER_BWRAP_PATH` build variable (the Nix dev shell of `flake.nix` sets it on Linux, so `auto` picks staging in `nix develop`). A candidate is
refused when it is relative, resolves into the project, is not a regular executable, is **setuid
or setgid** (refused, not allowed: a setuid bubblewrap runs with a privilege the sandbox cannot
reason about; unprivileged user namespaces are required), is owned by somebody but root or the
user, is group/other-writable, or has an ancestor directory that others can write (a sticky
root-owned directory such as `/nix/store` is fine). Tests: `a_bwrap_on_path_is_never_run` and
the `validate_bwrap` unit tests.

### Files of another group

Under bubblewrap programs can write only to files that belong to you and your main group (`id -gn` shows it). Linux
copies a file with its owner and group before the first change, and no other group exists inside. A program that tries it
anyway fails with `Value too large for defined data type` or `EOVERFLOW`. You meet this in projects that belong to a
team's group, or if a service with another main group works in the same folder. Landlock has no such limit.

Before each program ader looks at what lies directly in the project, or in each folder of `allow.write` (at most 200
entries each). If most of it belongs to another group or user, `auto` uses Landlock and `backend = "bwrap"` refuses to
run the program. With hosts in `allow.net`, which only bubblewrap can enforce, `auto` refuses, too. The group of the
folder itself does not matter. The message names both groups and what helps. For files of the group `team` and your main
group `users`:

```sh
sg team -c ader          # start ader with the team's group as main group
chgrp -hR users .        # or give the files to your own
```

If only some files belong to another group, ader stays with bubblewrap. When a program fails at one of them, the
`sandbox_hint` says how to find and repair it:

```sh
find . ! -group users    # lists them
chgrp -h users <file>    # repairs one
```

ader runs none of these commands itself. But a file that a program under bubblewrap changes, or replaces as `sed -i`
does, is put into the project as a new one. It gets your main group, or the group of the project if its folder has the
set-group-ID bit.

### Minimum kernel and features

| feature | needs |
|---|---|
| native backend | Linux 6.2, Landlock ABI 3 enabled (`landlock` in the active LSM list) |
| TCP bind/connect denied by Landlock | ABI 4 (6.7), best effort on top of seccomp |
| signal and abstract-socket scope | ABI 6 (6.12), best effort |
| pathname UNIX socket connect denied | ABI 9, best effort |
| `bwrap` backend | bubblewrap with `--overlay` and `--overlay-src` (added in [0.11.0](https://github.com/containers/bubblewrap/releases/tag/v0.11.0), tested with 0.11.2 and 0.13.1), unprivileged user namespaces, overlayfs usable in a user namespace (Linux 5.11+) |
| seccomp filters | x86_64, aarch64 or riscv64 |

In a container, the native backend also needs `openat2` for project write access. The readiness
check tests Landlock separately. If the container blocks `openat2`, the check can pass and a call
with write access can still fail before the program starts. The error names the path it could not open.

Other architectures have no backend, so `exec` is refused there unless `backend = "off"`. On
other operating systems the `ader-sandbox` crate compiles and reports "unsupported platform";
`exec` is refused the same way. Only the Linux build was run; the Darwin build was checked by
evaluating the dev shell (`nix eval .#devShells.aarch64-darwin.default.drvPath`, bubblewrap is
only added on Linux) and by compiling the workspace with the Linux modules cfg'd out. It was not
built for a real Darwin target.

## What is granted

**Read** (and execute): the `[allow] read` paths; the system directories `/usr`, `/bin`,
`/sbin`, `/lib*`, `/nix/store`, `/run/current-system/sw`; a list of files in `/etc` (`passwd`,
`group`, `hosts`, `nsswitch.conf`, `ld.so.cache`, `ssl`, `localtime`, ...; `crates/sandbox/src/lib.rs`);
the directories of `PATH`; `/sys/devices/system/cpu`; what `sandbox.read` lists. Not `/etc` as a whole, not
`$HOME`. A directory of this list that a program has replaced with a link since the task began is left out:
a grant follows links.

What the user denies in the `[allow]` paths is left out: `.env` files and the paths of `hooks.deny`
([what programs see](budgets.md#what-programs-see)). ader does not look for them in `sandbox.read`, the directories of
`PATH` and the system directories.

**Write** (read, write, execute): the `[allow] write` paths minus the protected paths, a private
scratch directory per call (`HOME` and `TMPDIR`; deleted afterwards), and `/dev/null`,
`/dev/zero`, `/dev/full`, `/dev/random`, `/dev/urandom`, `/dev/tty`. With bubblewrap `/tmp` is a
private tmpfs.

Even with the sandbox off, ader passes programs only the three standard **file descriptors**
(0 for input, 1 for output and 2 for errors). If ader cannot list and close inherited descriptors,
it starts no program.

**Environment**: nothing is inherited except `LANG`, `LC_*`, `TZ`. `PATH` is rebuilt from ader's
own `PATH` without empty, relative and project entries (the same list `allow.exec` is resolved
against); `HOME` and `TMPDIR` are the scratch directory; `TERM=dumb`. ader itself starts the
helper with an empty environment, so a secret does not even pass through it. `[sandbox.env]` adds fixed
values.

**seccomp** (deny-list, answers `EPERM`): `socket` and `socketpair` for every family but
`AF_UNIX` (with bubblewrap `socket` also creates TCP sockets over IPv4 and IPv6), and, on the native
backend when Landlock enforces an ABI below 9 (it cannot scope
UNIX sockets there), `socket(AF_UNIX, ...)` as well (`socketpair` stays: it has no name and
connects nothing outside the program's own processes, and build tools use it); `ptrace`, `process_vm_*`, `pidfd_getfd`, `kcmp`; `mount`, `umount2`, `pivot_root`,
`chroot` and the new mount API; `unshare`, `setns` and `clone` with a namespace flag;
`init_module`, `finit_module`, `delete_module`, `kexec_*`; `add_key`, `request_key`, `keyctl`;
`bpf`, `perf_event_open`, `userfaultfd`; `open_by_handle_at`, `name_to_handle_at`; `swapon`,
`swapoff`, `reboot`, `acct`, `quotactl`, `vhangup`; `prlimit64` that sets a limit of a process it names by its
number, because a program could keep ader from cleaning up after it (`ulimit`, `setrlimit` and `prlimit <command>`
do not name one and work, and so does reading). Answered with `ENOSYS`: `clone3` (its flags
cannot be inspected, libraries fall back to `clone`) and `io_uring_*`. On x86-64 every syscall
number with bit 30 set (the x32 ABI, which shares the native architecture tag) is answered with
`EPERM` as well, so a denied call cannot be reached under its x32 number. Everything else is
allowed, so Git, Cargo, rg and Bun can run.

Even when `allow.exec` includes `git`, all of `.git/` is by default read-only for sandboxed
programs. Git can show history and differences [when it can find the repository](#git-in-subfolders-and-linked-worktrees).
It cannot stage, commit or merge unless you [switch that on](#commits-by-programs). ader leaves the edits in the working
tree for you to review and commit.

**Programs have no network by default.** Run `npm install`, `cargo fetch` or `pip install` yourself outside
ader. To let a program download packages instead, use bubblewrap and list the registry hosts in
[`allow.net`](network.md#allownet) in your global file. See the [two ways to use Cargo](#cargo).
Without a network npm and pnpm do not try again, so they fail at once. When a program failed because it missed
the network, the result has a `sandbox_hint` that says so.

### Tests that start a local server

Many tests start a small server and connect to it. **With bubblewrap this works** without any setting. Each call of
`tools.exec`, and each MCP server that is a program, has a network of its own that holds only what it started itself:

- `localhost`, `127.0.0.1` and `::1` lead to servers of the same call. A development server or a database that runs on
  your machine is not there, nor is a server from an earlier call. Start the server and what uses it in one call,
  or list a server of your machine in [`allow.net`](network.md#a-server-on-your-machine).
- Nobody outside the call can connect to its servers.

**With Landlock such tests fail** (`listen EPERM`, `Operation not permitted`). Programs share the network of your machine
there, and Landlock can only tell ports apart, not addresses. So ader allows no network sockets at all.
[Use bubblewrap](#where-bubblewrap-comes-from) for these projects.

In both cases the result of a failed program has a `sandbox_hint` with the reason. ader reads it from the program's
output, so a program that gives neither an address nor an error number gets no hint.

Bubblewrap starts every program in a network namespace with nothing but a loopback interface. seccomp therefore lets
`AF_INET` and `AF_INET6` sockets of type `SOCK_STREAM` with the protocol TCP through there, and nothing else besides
UNIX sockets. On the native backend it refuses both families.

With an empty `allow.net` the job carries `net: "none"`. With entries it carries
`net: { proxy: { handoff } }`, which only bubblewrap accepts. The helper inside the sandbox then listens on
`127.0.0.1:3128` of the private network namespace and passes that socket to ader over the UNIX socket `handoff`
(mounted for this alone, and closed by ader before the program starts); ader accepts connections on it from
outside. The native backend refuses such a job: Landlock can limit the port of a connection, not the
host, so `exec` is a `Violation` there. [network.md](network.md) describes the proxy.

## Git in subfolders and linked worktrees

Start ader at the repository root if you want Git to see the whole checkout. When the project is
only a subfolder, Git may report “not a git repository” because it cannot find `.git` above the project.
For history in that subfolder, add the following to your [global file](config.md). Replace the path
with the absolute path to the repository's `.git` directory. When Git fails for this reason, the `sandbox_hint`
of the result shows these lines with your path. If you already have a `read` list
under `[sandbox]`, add the path to it.

```toml
[sandbox]
read = ["/path/to/repository/.git"]

[sandbox.env]
GIT_DISCOVERY_ACROSS_FILESYSTEM = "1"
```

The variable lets Git look above the mount point of the project. Use `git diff -- .` or
`git status --short -- .` to check only this subfolder. Without `-- .`, Git may report files
outside it as deleted or modified, or fail with a permission error.

At the root of a **linked worktree**, `.git` is a file. Use just the `[sandbox]` and `read` lines
above, pointing to the **main repository's** `.git` directory. With [`git = "commit"`](#commits-by-programs) you need neither.

In either case, `sandbox.read` lets **every sandboxed program** read the whole Git history, including committed
files outside the project. Put it into a [section for this project](config.md#settings-for-one-project): under `[sandbox]` it
applies to all projects.

## Commits by programs

By default ader leaves its edits in the working tree and you commit them. If you want tasks to commit, add this to
your [global file](config.md):

```toml
[allow]
exec = ["git"]

[sandbox]
git = "commit"
```

It needs [bubblewrap](#where-bubblewrap-comes-from) and Git 2.33.1 or newer. The model is told to commit only when the
task or the project's instructions ask for it. A project's `ader.toml` can switch it off with `git = "read"`, but never on.
The setting holds for every program in `allow.exec`, for example for a release script. To allow it in one project only, use
a [section for that project](config.md#settings-for-one-project).

**What you get.** Programs work on a private view of the project's `.git`. When the program has ended, ader looks at what
it changed there. It takes over new commits, branches, tags and staged files together with the files of the project: all of
it or nothing. `applied_changes` counts each branch, each tag, `HEAD` and the index as one. Each move of a branch is in
the reflog, as `ader: ` and the first two words of the command, so `git reset main@{1}` takes you back, and
`git switch -` finds the branch you were on. The [audit log](security.md#local-files) lists the moves with the old and new
commit under `git_refs`. A new branch follows none of a remote yet, also not with `--track`: `git push -u` sets that.

| Works | Does not work | Do this instead |
|---|---|---|
| `add`, `restore`, `rm`, `commit`, `commit --amend`, `reset` | a stash that lasts longer than the call | commit on a branch of its own |
| `stash apply` of a stash you have | `stash pop` or `drop` of it | do it yourself |
| create branches, `switch`, `checkout` | remove or rename a branch | do it yourself |
| create tags | move or remove a tag | do it yourself |
| `git mv` of a file | `git mv` of a folder | `mv`, then `git add -A <old> <new>` |
| `merge`, `revert` and `cherry-pick` of one commit, also over several calls when there are conflicts | a rebase, `git am`, or a `cherry-pick` of several commits, that is left open | finish or abort it in the same call, for example with `sh -c`, or merge |
| stage solved files in a rebase you have open | continue or abort it | do it yourself |
| commits in a submodule | `submodule update`, `--recurse-submodules` | switch or merge without it, then `git -C <submodule> checkout <commit>` |
| | `git rm` of a submodule: it removes the files and then fails | do it yourself; `git -C <submodule> checkout .` brings the files back that Git tracks |
| `bisect run` with `bisect reset` in the same call | a `bisect` that is left open | do it yourself |
| `status`, `diff`, `log`, `blame` | change settings, remotes, hooks, `.git/info` or notes; `gc`, `init`, `worktree add`, `submodule add`, `sparse-checkout` | do it yourself |
| | `push` | do it yourself |
| | add files over 512 MB, or files with a [filter](#files-with-a-filter) such as Git LFS | add them yourself |

If a program does something that does not work, it fails, or the call is a `Violation` that names the place. After a
`Violation` the repository and the project's files are as they were before the call.

**While you work in the same repository**, your version stays. If you commit on the same branch, switch branches, stage
something or end a merge while a program stages or commits, nothing of the call is applied and the result says so. The same
holds if you move or remove the branch it goes to. A `git status` or a commit on another branch is no conflict. In a
repository with the `reftable` format every new commit or branch of yours is one. ader compares what the program changed, not
what it read: a merge has the commits its branch had when the call started, also if you move that branch meanwhile.

**The author** is the `user.name` and `user.email` of the repository or of your global Git configuration, also from an
`includeIf "gitdir:…"`. `author.*`, `committer.*` and `user.useConfigOnly` count as well. If you have no address there, a commit
fails, and the model is told to ask you and not to make one up. Outside ader, Git would try to build one from the names of
your account and your computer. To mark what programs commit, set the author in your global file:

```toml
[sandbox.env]
GIT_AUTHOR_NAME = "ader"
GIT_AUTHOR_EMAIL = "ader@example.org"
```

From your global Git configuration programs also get `core.excludesFile`, `core.attributesFile`, `core.autocrlf`,
`core.eol`, `core.hooksPath` and the hooks that it defines itself (`hook.<name>.command`, since Git 2.54). They get nothing
else, because it can hold credentials. ader reads neither the system configuration nor an `includeIf` with another
condition. It compares a `gitdir:` with the project's repository only, and what comes from there holds for the submodules, too.

**Commits are not signed**, because programs have no access to your keys. If your global configuration asks for signatures,
the result says that they are missing. `git rebase -f -S <commit>` signs what came after `<commit>`. If the repository's own
configuration has `commit.gpgSign`, `git commit` fails and needs `--no-gpg-sign`.

**Hooks run inside the sandbox**: without a network, with an empty home directory, and with the programs they
[find there](#toolchains-and-package-caches-in-the-home-directory). ader skips none and runs none outside. A hook that does not
find a program it needs fails as it would outside, and stops the commit if it runs before it. A hook that is written to skip
a check when a file or a program is missing skips it here, too. A hook can stash files and restore them, as `lint-staged` and
`lefthook` do.

**Linked worktrees and submodules** work. For a linked worktree ader opens the main repository's `.git` to programs, so
they can read its whole history. It needs no entry in `sandbox.read`. The main checkout and other worktrees keep their branch,
index and settings. A program does not see their files, so `git worktree list` calls other linked worktrees `prunable` there.
Up to 100 submodules that are set up take commits too.

`.git` stays read-only, and the `sandbox_hint` gives the reason, in these cases:

- The project is a subfolder of a repository, or itself the checkout of a submodule.
- `allow.read` does not cover `.git`.
- Git is older than 2.33.1.
- Programs cannot see a hook, or a file that the configuration names: `core.hooksPath`, `core.excludesFile`,
  `core.attributesFile`, `include.path`, or a link in `.git`. Git would commit without it and say nothing. List the place under
  [`sandbox.read`](#what-to-share). If a path in the repository's configuration starts with `~`, write it out there first,
  because programs have an empty home directory.
- ader cannot read your global Git configuration or the repository's as Git does, because an `includeIf "gitdir:…"` has a `[`
  or a `\` in its pattern, or because a file is larger than 16 MiB. A commit could have the wrong author.
- Programs run under Landlock. They write in place there, so nobody could check the changes first. ader says that once per task.

It also stays read-only for a repository nested in the project that is no submodule, and for [MCP servers](mcp.md).

**Speed.** A call that leaves Git alone takes as long as before. `git add` and `git commit` take
[some tenths of a second](#other-costs).

### Files with a filter

Some files go through a filter before Git stores them (`filter=…` in `.gitattributes`): Git LFS keeps their content elsewhere,
other tools encrypt it. The command is mostly in your global or system configuration, which programs do not see. Git would
then add the content as it is, without a word. So ader refuses new content for such files unless the repository's own
configuration defines the filter. The program then needs to find the command in the sandbox.

What counts is the `.gitattributes` in each new commit, the staged one, and the one in the working tree when the program ends.
So a commit on a branch without the filter and a switch to a branch with it need two calls.

After a program switched branches, files of Git LFS can be the small pointer files. `git lfs checkout` puts the content back.

### Limits of commits

- If a call meets a conflict at the last moment, new objects can stay in `.git/objects`. Nothing refers to them. `git gc`
  removes them later.
- If ader is killed in the milliseconds in which it takes over what a program did, a part can be missing, for example the
  switch to a new branch, or a commit whose files are in the project already. `.git/index.lock` or the lock of a branch can
  stay behind. Git then names the file to remove.
- What you do in the last milliseconds of a call can be too late for it to notice. If you move a branch just when a program's
  switch to it arrives, `HEAD` is on your commit and the files are those of the one before, as with two `git` commands at once.
- With the `reftable` format and a disk that is full to the last few kilobytes, a new branch can stay after an error. The
  message says that the repository could not be put back, and your files are as before.
- Two marks that a program sets in the index do not arrive in yours: `git update-index --assume-unchanged` and
  `--skip-worktree` could hide changes from you. The ones you set stay. A file that a program only announced with
  `git add -N` stays untracked.
- `.git/COMMIT_EDITMSG` keeps the text of your last commit, because you may have it open in an editor. The next call cannot use
  the text of a commit that a hook refused.
- ader knows content that a program stored without a commit, for example with `git add` and `git reset`, only in the same
  session. In a later one a program can add it to a file with a [filter](#files-with-a-filter).
- In a sparse checkout, a merge or switch that changes files outside of it is refused.
- A partial clone does not load missing objects. Objects in an `alternates` folder outside the project need an entry in
  [`sandbox.read`](#what-to-share).
- In the `reftable` format ader does not notice when a program drops one of your older stashes. It stays in the repository.

## Toolchains and package caches in the home directory

Programs do not see the home directory: `HOME` is an empty directory for each call. So `cargo` does not find
its downloaded packages, and a program that is only a link into the home directory (`npx` of nvm, a global npm
package, a tool of uv or pipx) cannot start. Two keys of the **global** `ader.toml` change that, for the
programs of `exec` and of [MCP servers](mcp.md#servers-that-are-programs) only. `tools.fs.*` does not see the
entries, and programs cannot write there.

* `sandbox.read` lists what programs may read and execute: absolute paths or `~/…`, directories or files.
* `[sandbox.env]` sets variables, because a program looks for its files below `HOME` unless it is told
  otherwise. It applies with `backend = "off"` too. **Never put a secret there.** ader does not mask these
  values: one that a program prints is in the logs and goes to the model.

Combine the paths you need in one `read` list and the variables in one `[sandbox.env]` table.

### Cargo

Choose how Cargo gets its packages.

* **Reuse your cache.** Run `cargo fetch` outside ader first. The settings below give Cargo read-only
  access to your cached packages. You can build with `cargo build --offline`. Even with the registry
  in `allow.net`, Cargo cannot save new packages to this `CARGO_HOME`.
* **Download during a build.** Omit the `CARGO_HOME` setting and the `~/.cargo` paths below.
  Use bubblewrap and [allow the registry hosts](network.md#cargo). Cargo gets a writable cache
  for one call. A separate `cargo fetch` inside ader will not populate the next call's cache.

For the first option, use these lines. Without rustup, leave out `"~/.rustup"` and `RUSTUP_HOME`.

```toml
[sandbox]
read = ["~/.cargo/registry", "~/.cargo/git", "~/.rustup"]

[sandbox.env]
CARGO_HOME = "~/.cargo"
RUSTUP_HOME = "~/.rustup"
```

Add `"~/.cargo/config.toml"` if your builds need its settings and it holds no token. Under Landlock a new
project needs `Cargo.lock` and `target/` before its first build in ader
([why](#native-split-grants-with-fail-closed-scan-and-detection-afterwards)).

### Other package managers

**Node** (nvm, and global packages in `~/.npm-global`; the `bin` directories have to be on `PATH`):

```toml
[sandbox]
read = ["~/.nvm/versions/node", "~/.npm-global/lib"]
```

**Go**:

```toml
[sandbox]
read = ["~/go/pkg/mod"]

[sandbox.env]
GOMODCACHE = "~/go/pkg/mod"
```

**Python** (uv; for pipx list `~/.local/share/pipx/venvs`):

```toml
[sandbox]
read = ["~/.local/share/uv/python", "~/.local/share/uv/tools"]

[sandbox.env]
UV_PYTHON_INSTALL_DIR = "~/.local/share/uv/python"
```

**Maven**: `read = ["~/.m2/repository"]` (not tried).

### What to share

**List the directory with the packages, never its parent.** Only what is listed becomes visible. With the lines
above these files stay out of reach: `~/.cargo/credentials.toml`, `~/.npmrc`,
`~/.local/share/uv/credentials`, `~/.pypirc`, `~/.netrc`, `~/.m2/settings.xml`. If you list `~/.cargo`,
`~/.local/share/uv` or `~/.npm` as a whole, programs can read the tokens and logs in there. They could print
them, or send them to a host in `allow.net`.

**Limits of read-only caches**

* A crate that was downloaded but never unpacked: cargo fails with "failed to unpack package". Build once
  outside ader, or run `cargo fetch`.
* Go's build cache: it is in the empty `HOME`, so every call compiles from the start.
* The package cache of uv: uv locks it for writing even to read it, so listing `~/.cache/uv` makes uv fail.

How entries are read:

* An entry that does not exist is skipped. A relative path, the home directory or one above it, ader's own
  configuration and cache directories, the temporary directory, `/proc` and `/dev` are errors
  ([config.md](config.md)). `..` and links are judged by where they lead.
* An entry that is a link, or lies behind one, is found under the name you wrote and where it leads. One with
  `..` is found only where it leads, and so is one in `/run/current-system` under bubblewrap.
* An entry is not followed through a link inside the project or a write root: a cloned repository or a script
  could point that link anywhere. Such an entry is left out.
* An entry around the project changes nothing about the project's own rules.
* What an entry leads to is fixed when ader starts. After an update that moves a link, start it again.

ader helps to find a missing entry. When a program cannot start because it, or the interpreter in its `#!`
line, is where programs cannot read, the error says which path that is. Under bubblewrap the links on the way
there have to be listed too, so the error names the first one that is missing.

When `cargo`, `go` or `mvn` ends with an error, its output says that it could not get a dependency, and
`~/.cargo/registry`, `~/go/pkg/mod` or `~/.m2/repository` exists but is not listed, the result has a
`sandbox_hint`. It says no more about the home directory than that. ader looks for a few phrases of these
programs in the first `hooks.truncate_kb` of the output; those of Maven are from its documentation.

Tried by hand on NixOS with both backends: cargo with the real package cache, cargo through rustup, npx, npm and
a global npm package, a Python and a tool of uv, `go test` with a module cache.

## Protected paths inside a writable project

The protected set is the one `tools.fs.*` uses: the names `.git`, `.ader`, `ader.toml`,
`commondir`, `gitdir`, `HEAD` (ASCII case ignored) at any depth, a directory that directly
contains an entry named `HEAD`, the hooks directories and included config files that the git
configuration names (`gitconfig.rs`).

### Git configuration

The first `fs.write`, `fs.remove`, `fs.rename` or sandboxed `exec` with write access searches
for repositories once per task, and again after a directory it could not look into has been
opened. The host searches the project and the resolved `allow.write`
roots breadth-first, then the remaining `allow.read` roots. It visits ignored directories
and skips directory symlinks. Startup, reads and listings do no search. Cancellation or the
script deadline stops an unfinished search. The next change starts it again.

For example, if only `area/transit/out` is writable and `area/vendor/.git/config` sets
`core.hooksPath = ../transit/out`, the entire write root is protected. The host checks
`area/vendor` even if the script cannot read it. This grants the program no additional access.

The index keeps repository directories. Each change rereads their settings and checks the
repositories above the target. An edit to a known configuration therefore takes effect on
the next call. The host reads Git configuration as text without running Git. A relative
`core.hooksPath` starts at the worktree. A relative `include.path` starts at the including
file's directory. The included file and its configured hooks directory are protected even
when they do not yet exist. A `.git` file can point to a worktree or submodule's Git directory.
The host also reads `commondir`, the common configuration and `config.worktree`.

Each symbolic link on the way to a hooks directory or included file is itself protected.
Other files in the link's target keep their normal permissions.

If `.git`, its `hooks` directory, a file in it or a configuration file is a symbolic link, what it leads to is
protected. With `.git/hooks -> ../tools/hooks`, for example, nothing in `tools/hooks` can be changed, even while
`core.hooksPath` names another directory. The global configuration is read through a link, too.

Some directories only keep their place. They cannot be removed, moved or replaced, but what is in them keeps its
normal permissions. Under Landlock a program cannot create or remove entries beside them either. There are two kinds:

- A path can lead into a directory and out of it again, like `core.hooksPath = tools/sub/../hooks`. A link in the
  place of `tools/sub` would send Git to other hooks.
- A link in a hooks directory can lead to a directory. Git does not run that one, but it would run a file in its place.
  What is in it is free, like everything else that a hook uses.

A regular file can be in the way of hooks or settings, like `tools/file` with `core.hooksPath = tools/file/hooks`. Git
finds nothing there until a directory takes the place of the file. So the file is protected, too.

A rename can move a repository with its hooks and includes. If moving it would change which
external paths its settings name or its hooks link to, or if such a path leads through the old place,
`fs.rename` refuses the move. A successful move updates the index.

The search stops after 1,000,000 entries. The host keeps the repositories found so far and
reports the incomplete search once per task, naming the root where it stopped. A directory
that cannot be listed is still checked for `.git` by name. Entries that disappear are skipped. A
Git configuration file larger than 16 MiB, including an included file, causes a `Violation`
(rule `sandbox`) before a write or the start of a program. So do a hooks directory that this user
can enter but not list, and an unexpected error, for example of a network drive.

Under Landlock a program can take the permissions of the user's own files away and give them back in its next
call. So ader does not treat what it cannot open as missing:

- **Closed to its owner, and part of a repository ader knows:** the `.git`, a configuration file, an included file, a
  hooks directory or a directory on the way to one of them. Every write and every start of a program is refused (rule
  `sandbox`). The message names what is closed. `chmod u+rwX` usually opens it. ader closes a `.git` itself if a
  program made it and it cannot be moved ("Names that ader moved away"), so check it before Git runs there.
- **Any other directory in the project or a write root that is closed to its owner:** there can be a repository in it.
  ader names one of them after the search. `tools.fs` and bubblewrap go on, but hooks and includes elsewhere that such
  a repository names are not protected. The native backend starts no program until they are all open. What has been
  opened is searched before the next write or start of a program.
- **A closed directory in a read root outside these:** skipped without a notice, because home directories are full of
  them.
- **Closed by somebody else:** skipped, because no program of this user can open it. If the path to hooks or settings
  leads into such a directory, it keeps its place.

With bubblewrap a program cannot hide a repository this way: changes that would close a directory with something
protected in it to its owner are refused.

Each sandboxed program also has its own write-root walk. Landlock omits protected paths
from its grants and refuses an incomplete walk (limit 1,000,000 entries). Bubblewrap uses
up to 100,000 entries to find read-only mounts. It can proceed after a partial walk because
the host checks every staged change against the protected paths before applying the batch.
Links themselves are checked at apply. Mounting a link read-only would also cover its target.

### bwrap: staging

1. Each write root is mounted as an overlay: lower = the project, upper and work directories in
   a private directory **outside** the project (below `$XDG_CACHE_HOME/ader/stage/`, or
   `~/.cache/ader/stage`, or `<temp>/ader-stage-<uid>`), mode 0700. For every backend the
   directory is created if missing, refused if it is a symbolic link or belongs to another
   user, and only then set to 0700 through the checked descriptor. Existing protected paths found
   by the write-root walk are bound read-only over the overlay, so `git status` and friends see them but
   cannot change them. With [`git = "commit"`](#commits-by-programs) the project's `.git` gets an overlay of its own
   instead, with settings, hooks, remotes and packs read-only in it. In step 2 ader's own Git processes look at it, in a
   sandbox as well. Nothing outside the write roots is mounted again: staging shows no more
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
   paths, no symlinked parent. A symlink cannot take the place of a missing parent of a
   protected target either. Anything an existing directory loses by a removal, a replacement
   by a file or link, or an opaque replacement is searched for protected entries first, and so is
   a directory that a new mode would close to its owner; a directory that cannot be read counts as
   protected. Cancel and deadline are checked throughout.
4. **Two-phase apply** (`crates/tools/src/stage.rs`). *Prepare*: all new content is built in a
   private directory `.ader/tmp/apply-<id>/` of the project (or `<root>/.ader-apply-<id>` for a
   root outside it; roots that share a directory share one, created once), so on the project's
   own file system. Each path component is created with `mkdirat` and opened with `O_NOFOLLOW`:
   a symlinked `.ader` or `.ader/tmp` is refused, and the directory is then used only through
   its open descriptor. Every entry is created exclusively and without following links. The
   host sets mode and modification time through the open descriptor, drops set-id bits and
   preserves hard links made in the same call.

   The host writes files in groups of up to 128 and keeps their original descriptors open. It
   then calls `fsync` on each one, up to 16 concurrently, so the file system can share journal
   commits. A write error can first appear at `fsync`. Even a failure on the last file
   discards the entire set of changes, including files synchronized in earlier groups.

   **Concurrent edits.** A program's changes are applied together or not at all. If somebody
   else changed something the program changed as well, none of them is applied and the other
   version stays. This also holds for build output and other files Git ignores. The changes of
   one program can depend on each other: applying only one half of a move would delete the
   only copy of a file, and the output of two builds does not fit together.

   The search for protected paths also records which files and directories there are. Then
   ader updates the timestamps of the project's `.ader` directory and reads its change time
   (`ctime`) from the filesystem. If it cannot do that, it uses the call's private staging
   directory. What is newer, was not there before or is missing now is somebody else's work.
   `sandbox_hint` names up to ten such places and what happened:

   | Word | What somebody else did where the program changed something |
   | --- | --- |
   | `changed` | Wrote or replaced it, or something in a directory the program removed or replaced. Or gave it other permissions. |
   | `removed` | Removed it or moved it away. |
   | `replaced` | Put another directory in the place of this one or of one above it. The files in it can be old. |
   | `new` | Created something of the same name, or moved it there. |

   There is no conflict if both wrote the same bytes with the same permissions, both removed the
   same thing, or both put different files into one directory, even a new one. Permissions of a
   directory that only somebody else changed stay as they are.

   ader checks every place after preparing the new content, before it touches the project. It
   checks again right before each rename, and a conflict found then rolls everything back. For
   that check and the rename it tries to lock the directory, as `tools.fs.write` does, so two
   ader processes do not replace each other's version unseen. If the filesystem supports it, a
   rename never replaces a file that appears in the last moment.

   ader is stricter with what happens after the program ended. Once the first change is in place
   it cannot stop halfway, so it then compares only files of up to 1 MiB. And a directory that
   appears while ader applies the changes is `new`, even if the program created one as well.

   `exec` still returns the program's exit code and output, with `discarded_changes`. A
   sandboxed MCP server uses its start time across exchanges. Its answer has no
   `sandbox_hint`, so the message is an error of the call.

   **Commit and rollback.** ader moves each original aside into the private directory and
   records each step in a journal. Any error rolls everything back. If somebody else changed or
   removed the program's version after it was in place, it stays that way. The error then names
   the directory that keeps the original. Only after the whole batch succeeded are the
   moved-aside originals deleted (failing to do that is reported, see the known limits, and
   never undoes the commit).
   Directory mode changes, including that of a write root itself, are journaled with the complete
   original mode (set-id and sticky bits too) and come around the content: a directory that
   ends up read-only is made so after what is inside it is in place (deepest first), one that
   becomes fully accessible before it. A new directory has its mode from the start. Only one
   that its owner cannot read, write or enter gets it after the commit, because ader could not
   move it otherwise. If somebody has changed that directory by then, it stays as it is. If
   rolling back itself fails, the error says so and names the directory that still holds the
   originals, which is then kept.
5. Cancel or a deadline before the commit starts: nothing was changed, the result says so. The
   clock is looked at while reading the upper directory, while checking and comparing, and while preparing
   (every 16 files, and every 16 MiB of a copied file, which is copied in 1 MiB chunks). Each
   worker checks for cancellation and both deadlines before every `fsync`. A stop leaves
   queued files unsynchronized. The host waits for calls already in progress before cleanup,
   so a slow file system can still delay the return. The
   effective limit is the command's `timeout_s` or the script's deadline, whichever is first. The
   command's timeout yields a result with `timed_out: true` and `discarded_changes`; when the
   timeout hits while the changes are still being read, their number is unknown and
   `discarded_changes` is left out. A cancel or the script's limit ends the call with an error.
   Once the commit has started it is finished or rolled back, never abandoned.
6. A rejected, failed or cancelled batch is never silent: a `Violation` (rule `protected`) names
   the paths and says "NOT applied", or a host error says that nothing was changed (or what
   could not be restored). The staging directory is removed in every case.

A call's result carries `applied_changes` (when > 0). Of a [commit](#commits-by-programs) each branch, each tag, `HEAD` and
the index count as one. A call that timed out, hit the output
cap or met a conflict applies nothing and says `discarded_changes`. The call holds the project lock (below) from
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
`git init` in a subdirectory is refused too, also with `git = "commit"`; `mkdir .git2` (not protected) and `cargo build`
into a missing `target/` work. The cost of the initial search depends on tree size. The
cost of applying the batch depends on what changed (measured below).

### native: split grants, with fail-closed scan and detection afterwards

Landlock grants are additive, so a protected entry cannot be carved out of a writable directory:
the writable directory is not granted; each write root becomes the smallest list of paths that
covers it minus the protected ones (`crates/tools/src/sandbox.rs`).

* The scan has limits: 1,000,000 entries, 256 levels below a write root, and paths of 4,000
  bytes. If there is more, or a directory cannot be read, the call is **refused** with
  `Violation` rule `sandbox`; a subtree that was not examined is never granted. Hardly any
  project comes near the depth. One that does needs bubblewrap.
* **A program gets only what the scan looked at.** The helper opens the granted paths a moment later. It
  follows no symlink then, and a directory has to be the one from the scan (device and inode). If
  somebody put another one there meanwhile, the program does not start and the call fails with
  "… was replaced while the program was being started. Run it again." A replaced file is no
  problem, because many editors save that way. What is gone by then is left out. If ader cannot open
  something for another reason, the program does not start either, and the error names the path.
* **Mounted twice.** A Landlock right belongs to a directory and holds wherever that directory is
  mounted. If one is mounted in two places inside the write roots, and something in only one of
  them is protected, the call is refused (rule `sandbox`).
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
  against that. ader only makes sure that a program cannot hide [Git's settings](#git-configuration)
  this way. A policy that needs more must use bubblewrap (`backend = "bwrap"`); there is no
  config switch that makes native refuse, because every project has such files.
* **A program cannot create entries directly in a directory that holds a protected entry**,
  above all the project root: `touch new-file` in the root fails. When a program fails with a
  permission error the result has a `sandbox_hint` saying to create the directory once with
  `tools.fs.write` (for example `target/.keep`), which is not sandboxed. A program cannot remove
  entries there either; after a refused removal the hint names `tools.fs.remove`.
* **`.git` is read-only for programs, with bubblewrap as well** unless you [let them commit](#commits-by-programs): `git status` and `git diff` work, `git add`,
  `git commit` and `git merge` do not. In both backends the `sandbox_hint` then says to leave the changes in the
  working tree. A hint is read from the program's error output, so a program that does not name the path or
  hides the error gets another hint or none.
* **Protected paths are searched too.** The scan starts from what git says about every write root, including repositories *above* it (a nested repo at `packages/app` with `core.hooksPath` inside a root `packages/app/work`), and a write root that is itself a protected path is not granted. The walk descends into git-configured directories only to find planted protected names (nothing there is granted), and the repeated walk keeps the names of the first.
* **Protected entries beside new ones (global config lookup).** Landlock refuses creating new entries directly in a directory next to protected entries (the lookup chain of the global config file): it can only deny a right for a whole directory. An explicitly granted descendant of a directory that is protected only for traversal stays writable on both backends; lookup integrity does not depend on it. This holds also when a larger grant encloses it (`["area", "area/transit/out"]`): the nested root is kept. Protection beats a nested grant: a nested root is dropped, as it was before it was kept, when something else is protected at it, above it or between it and the enclosing root (a git hooks directory that a repository beside it names, say); protected paths strictly below a kept root stay read-only. With bubblewrap a protected change that no read-only mount stops (a new `ader.toml`) is rejected when the staged changes are checked after the call, all or none, against everything the scan found protected; with Landlock the operation itself is refused (or, for a created protected name, [moved away](#names-that-ader-moved-away) after the call) and what the program did before it stays. With bubblewrap, a `mv` of a protected source can fail after the copy to a permitted destination was made (a move across the overlay is copy then remove); the source stays intact and a copy may be left at the destination.
* **A program can create a protected name** (`sub/.git`, `sub/ader.toml`) in a directory that
  has none, because Landlock cannot forbid a name. This is *detection after the fact*, and weaker
  than staging: after the call ader searches the write roots again. It
  [moves away](#names-that-ader-moved-away) **every** protected name that is new in a directory the
  program could write in, and returns a `Violation` (rule `protected`) that counts them and lists
  the first ten. The search runs on every way a call can end: success, failure, timeout, output cap
  and cancel. Before it, the program itself could have used the names (a hook that it started in the
  same call). They stay if ader is killed before the search is over, which a program can do itself
  below Landlock ABI 6. Use bubblewrap where that matters.
* **A program cannot hide what it planted.** It can take away the permissions of the directory that
  holds a protected name, or of one above it, also above the project. It can nest directories
  deeper than a path can be long, plant names by the hundred thousand, or fill the disk. The search
  (`crates/tools/src/leftovers.rs`) goes from one open directory to the next and follows no
  symlink. It gives the owner back the permissions it needs (only on directories of the running
  user), and sets each directory back to the mode the program left. It reads no file and keeps no
  list, so its cost only grows with the number of entries. A directory beyond the limits of the
  first scan is moved away as a whole: the program made it, or the call would have been refused. If
  the search cannot be completed (a directory of another owner), the call fails with a
  `Violation` and is never reported as a success.
* Search cost is paid on every call (see below). Symlinks are not granted; their targets follow
  the rules for the target. Programs cannot write in `.ader`. Each call gets its own scratch directory
  under the staging root, normally in the user's cache.

### Names that ader moved away

ader cannot tell who made a protected name that is new after a program under Landlock. It can be
yours: a repository that you created, cloned or moved while the program was running. So ader does not
delete what is there. It moves such names to a directory of the call, `.ader/removed/<time>-<pid>`, and
numbers them. The `.txt` file beside it says where each one was. You get a warning, also after a cancel:

```text
ader: warning: protected names appeared in the project while a program ran: `packages/lib/.git` (moved away). `.ader/removed/2026-12-28T07-49-12.345Z-4711.txt` says where to find what was moved, and how to get it back if it is yours.
```

The directory is closed (mode 000). Git runs commands from the settings of a repository, for example
`core.fsmonitor`, and many shell prompts run Git in every directory you enter. So do not go into it
before you know what is there. The warning also says if closing it does not help, because you are root
for example, or if the list may be wrong, which can happen on a network drive.

* **If one of them is yours, check it before you move it back.** The program could write in it and
  beside it. Read its `config` and `hooks` above all, and the hooks that `core.hooksPath` names. In
  this example:

  ```sh
  chmod 700 .ader/removed/2026-12-28T07-49-12.345Z-4711
  cat .ader/removed/2026-12-28T07-49-12.345Z-4711/1/config
  ls .ader/removed/2026-12-28T07-49-12.345Z-4711/1/hooks
  mv .ader/removed/2026-12-28T07-49-12.345Z-4711/1 packages/lib/.git
  ```

  Until then Git commands in `packages/lib` act on the repository around it.
* What is new in a directory that the program could not write in is not the program's. ader leaves it
  alone and does not mention it. One case it cannot see: if you, or a script of a second ader in the
  same project, move a directory there while the program is running, then what the program planted in
  it goes along and stays.
* If a name cannot be moved there, ader first deletes what the program left in its `$TMPDIR`, which goes
  with the call anyway, and tries again. Temporary files are often what fills a disk.
* What still cannot be moved, from another file system for example, gets another name where it is
  (`ader-removed-git-<number>`), and so do the protected names in it. The list does not have those, and the
  warning names only the first ten. `find <directory> -name 'ader-removed-*'` finds them. Run it for every
  directory in `allow.write` that is outside the project, too. It does not look into closed directories.
* A directory that is nested too deep to be searched goes to `.ader/removed` as a whole. If it cannot be
  moved, ader closes it (mode 000) where it is.
* On a full disk there can be too little room for another name as well. Some file systems also lack
  the option to rename a file without replacing an existing one. In either case ader closes the protected
  name where it is. Check what is closed before you open it with `chmod u+rwX`, or delete it. As long as
  it is there, no program starts under Landlock, because it could open the name again. If closing does not
  help, as root for example, the warning says that the name could not be removed. Then do not run Git
  there before you have deleted it.
* Two kinds of names are deleted in that case. A symlink has no mode of its own. Hard links share
  permissions, so closing one would close a file you may use. If ader cannot check the link count or
  clear the temporary directory, it leaves the hard link alone and warns you.
* For the first ten names shown, the warning gives the symlink target (long targets can be shortened)
  or the file's device and inode numbers. Another hard link can be outside the project. On Linux, check
  the device with `stat -c %d <directory>` and run `find <directory> -xdev -inum <inode>` on that device.
  The same inode number on a different device identifies a different file.
* The case of the letters does not matter. A build that writes a file `out/head` gets the warning every
  time, and each time ader takes the file away.
* ader never empties `.ader/removed`. When you no longer need its contents, check for mounts inside it,
  including bind mounts. **Unmount them first.** Both commands below descend into mounted directories
  and could change permissions or delete files there. After unmounting, run these commands in the project.

  ```sh
  find .ader/removed -type d -exec chmod u+rwx {} \;
  rm -rf .ader/removed
  ```

  Do not use `chmod -R`. A file in there can be another name of one that you use, for example an object that
  a local `git clone` shares with its origin, and would change there as well. Empty `.ader/removed` also
  before you delete the project or its worktree, because `rm -r` and `git worktree remove` stop at a closed
  directory. A tool that copies the whole project, such as `tar` or `rsync`, ends with an error there,
  unless you leave `.ader` out. Tools that follow `.gitignore` do not notice it.

With bubblewrap this does not happen. A program works on a copy there, so ader knows its changes from
everybody else's.

### Write does not imply read

Native grants write-only rights for `[allow] write` paths that are not in `[allow] read`: with
`read = ["src"]`, `write = ["out"]` a program can create files in `out/` but not read or list
them (`write_access_does_not_give_read_access`). The overlay of the staging backend shows the
lower files, so staging cannot do this: such a config selects native under `auto`, and is a
`Violation` ("without read access") when `backend = "bwrap"` is forced. With hosts in
`allow.net`, which only bubblewrap can enforce, `auto` refuses such a config as well.

### Project lock

`exec` and `fs.write`/`fs.remove`/`fs.rename` hold one exclusive lock of the `ToolHost`
(`crates/tools/src/lock.rs`, `ProjectLock`: `shared()` for `fs.read`/`fs.list`, `exclusive()`
for the rest, waiting is cancel- and deadline-aware), from the policy check to the end of the
body, so a host-side edit cannot interleave with staging and its apply step. The lock is per
`ToolHost` in one process; another ader process or the user's editor is not excluded.

**Do not let two aders work in the same directory.** ader checks a path and uses it a moment later. In
between, a program of the other ader can put a symlink in the place of a directory. So `tools.fs.*`
can be led to read, write or remove outside the project, and the apply step of bubblewrap to write
there (#98). Give each ader a worktree of its own that does not lie inside the other's directory.

## Known limits

* The staged check uses a strictly newer `ctime`. It can miss edits in the same clock
  tick. An editor can still write between the final check and the rename. In a project with
  over 100,000 entries, or with a directory ader cannot list, it does not know everything that
  was there before. A file the program changed can then come back after somebody deleted it,
  and old files somebody moved to the same place can be replaced. If the filesystem does not
  record when a directory was made, ader can take one that somebody made anew for the old one.
  Landlock writes directly and has no staged check.
* **Open files stay the old ones.** Under bubblewrap ader replaces what a program changed, it
  does not write into the old files. A process that already has such a file open, for example
  a server with its database, keeps using the old one. The same goes for a process that works
  in a directory the program replaced. ader does not see what they write there after its last
  look, and it is lost. Start them again after a program changed their files.
* The staged check can also be too strict. A file somebody only touched, linked or gave
  another mode counts as changed. A program that rewrites every file conflicts with an edit
  of any of them, even if it did not change their content.
* A lock a program takes in the project does not reach out of the sandbox. Cargo inside and
  outside do not wait for each other. If both build in the same `target/` at the same time,
  what the one inside built is usually discarded.
* **Later builds can miss an edit made during a build.** Make, Cargo and `tsc -b` compare
  modification times, which mislead them in two cases:
  - Somebody replaces a source file while a program builds in ader. Many editors, `git switch`
    and `tools.fs.write` replace a file instead of writing into it. A program that has already
    looked at the file still gets the old one, and its output is newer than the edit.
  - A program changes a source file, and somebody builds outside before that change arrives.
    The file is then older than their output.

  Save the file again or `touch` it, and the next build includes it (#80).
* The check for [files of another group](#files-of-another-group) sees only the direct entries of a folder. A project
  whose files belong to another group only further down keeps bubblewrap, and programs that change those fail with a hint.
* Under bubblewrap files of other users appear as files of `nobody` (65534), also those of root such as `/nix/store`. Programs
  that check who owns a file, as some test suites do, can fail there.
* A program gets no UDP, netlink, raw or other sockets, with bubblewrap neither. So `os.networkInterfaces()` throws in
  Node.js, and so do tools that call it, for example to print the address of a development server.
* The network proxy needs bubblewrap: with entries in `allow.net`, `exec` is refused under the native backend and
  with `backend = "off"`. Its own limits are in [network.md](network.md#known-limits).
* **Git discovery** stops at the project and the configured roots. A repository elsewhere on
  the machine can still point into a write root. Discovery looks for `.git` entries and skips
  the contents of `.git` and `.ader`. Repositories below a directory the host cannot list or
  beyond the search limit can be missed. If the user adds a repository elsewhere after
  discovery, the next task finds it. Within write roots the sandbox walk also skips entries
  reserved by name and directories set aside for the global configuration lookup. A write
  root kept separately below one of those directories has its own walk. Discovery does not
  interpret bare repositories' settings.
  The parser follows one level of unconditional `include.path`. It does not interpret
  `includeIf`, nested includes, system configuration, `GIT_CONFIG_COUNT`, `GIT_DIR`, `~user`,
  the prefix `:(optional)`, values that span lines or have quotes in the middle, or a
  `core.worktree` that names another directory. A hooks directory that only such a setting
  names is not protected. Neither is a script that the configuration runs as a command, for
  example with `hook.<name>.command`, `core.fsmonitor` or a filter. Only regular
  configuration files are read. The parser expects UTF-8 configuration text. The
  [project lock](#project-lock) does not prevent another process from changing settings
  during a call.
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
* With bubblewrap a program can connect to a UNIX socket that lies in a directory it may read, so do not list one
  that holds the socket of a daemon (an ssh-agent, Docker). Landlock refuses that from ABI 9 on, and below it there
  are no UNIX sockets.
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

### Applying build outputs

On the shared NixOS host below (ext4), two release binaries with LTO off alternated under
bubblewrap, first `d961fc6`, then the change for #43. Each of five rounds used a fresh
clone of ader at `c2fb984` per binary. Each ran
`cargo test --offline -p ader-config -p ader-credentials` with four build jobs and an empty
`target/`, then repeated it twice, adding a comment line to the config crate each time.
The model was a local mock. The script timed the whole `tools.exec` call and the part from
the shell's timestamp just after Cargo exited until the result arrived. All times are in
milliseconds. The machine was also running other builds.

| Interval | Runs per binary | Before median | Before max | After median | After max |
|---|---:|---:|---:|---:|---:|
| Fresh, whole call | 5 | 16,989 | 34,668 | 14,435 | 19,704 |
| Fresh, after Cargo | 5 | 8,591 | 17,193 | 6,329 | 7,427 |
| One line, whole call | 10 | 3,378 | 6,251 | 2,668.5 | 7,501 |
| One line, after Cargo | 10 | 1,357.5 | 3,371 | 853.5 | 1,712 |

During the part after Cargo, the median number of ext4 journal transactions fell from
978 to 118 on fresh builds and from 361 to 41 on rebuilds. These are differences between
samples of the file system's `/proc/fs/jbd2` counters taken every 5 ms, including activity
from other processes.

In a separate pair of runs, `strace -f -ttt -T -e trace=fsync` counted the same number
of calls in each binary, 969 on a fresh build and 358 on a rebuild. Counting overlapping
calls only once, time in `fsync` fell from 13.51 to 6.01 seconds on the fresh build and
rose from 1.95 to 2.59 seconds on the rebuild. Fewer transactions do not guarantee a
faster call when the disk is busy.

### Overlay teardown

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

### Other costs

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

With [`git = "commit"`](#commits-by-programs), also a debug build and a loaded machine, median of 15 calls after a `sync`:

| | 2 files | 40,002 files |
|---|---|---|
| `true`, `git = "read"` | 19 to 32 ms | 66 to 70 ms |
| `true`, `git = "commit"` | 19 to 25 ms | 66 to 76 ms |
| `git add` of one file | 0.11 to 0.15 s | 0.37 to 0.48 s |
| `git commit -a` of one file | 0.15 to 0.22 s | 0.45 to 0.47 s |
| the same commit without ader | 4 to 8 ms | 39 to 85 ms |

In this benchmark `ader --version` took about 1.1 ms
(previously about 1.13 ms). The same cargo, npm and bun runs also work under staging with no
pre-created `target/` or `node_modules/`; the tests print the timings with `--nocapture`.

The Git discovery measurement used a temporary project and a read-only checkout with
107,130 entries outside the contents of `.git` and `.ader`. On a shared NixOS machine,
the release test binary (LTO off) took 0.21 ms to set up the host. The first `fs.write`
including the search took 3.70 s with the filesystem cache as found. No cache was flushed.
With a warm filesystem cache, a first write including a fresh search took a median of
69.5 ms across nine new tasks. Nine further writes in the original task took a median of
0.79 ms each. A separate Linux test counted directory opens with inotify. Across 300
writes in one task, the search opened an unrelated directory once.

Reading the settings again on every change costs about 17 file system calls per known repository.
With 400 nested repositories one write made about 6,850 calls, with a single repository about 50
(counted with `strace`).

## Tested on

| host | kernel | Landlock ABI | bubblewrap | result |
|---|---|---|---|---|
| NixOS, x86_64, `uid 1000`, no cgroup delegation | 7.2.4 | 10 | 0.13.1 | native and `bwrap` both ran; `crates/cli/tests/sandbox.rs`, `sandbox_staging.rs` (with one ignored measurement), `sandbox_apply.rs` and the unit tests of `crates/tools/src/stage.rs`, `sandbox.rs`, `crates/sandbox` |
| GitHub `ubuntu-latest` | not verified | not verified | not installed by default | tests detect missing capabilities and report `SKIPPED` on stderr |

The tests live in the `ader` crate because the helper is the `ader` binary
(`env!("CARGO_BIN_EXE_ader")`).

### Testing another kernel or machine

```sh
cargo test -p ader --test sandbox --test sandbox_staging --test sandbox_apply --test sandbox_hookspath --test sandbox_overlay -- --nocapture --test-threads=1
cargo test -p ader --test sandbox_staging -- --ignored --nocapture   # timings
CARGO_PROFILE_RELEASE_LTO=false ADER_SCAN_TREE=/path/to/checkout cargo test --release -p ader --test sandbox_hookspath -- --ignored --nocapture
```

Each test prints `backend Landlock` or `backend Bwrap` for the backends that work, and
`SKIPPED ...: <reason>` for those that do not. A machine where both are skipped has tested
nothing. `ADER_BWRAP=/path/to/bwrap` selects the bubblewrap of the tests (it is still
validated). `perl -e 'print syscall(444,0,0,1)'` prints the Landlock ABI on x86_64.
