//! What `exec` hands to the OS sandbox ([`ader_sandbox`]): which paths the program may read and
//! write, its environment, and the process that runs it; and what happens to its changes
//! afterwards. The rules come from the same `[allow]` lists and protected-path rules that
//! `tools.fs.*` uses. See `docs/sandbox.md`.
//!
//! Two backends, tried in this order by `auto`:
//!
//! * **bwrap, staged:** every write root is an overlay; the program's changes land outside the
//!   project and ader checks them all before applying those without concurrent edits.
//! * **landlock, split:** the program writes in place, but only where the write roots minus
//!   the protected paths are granted; protected names created anyway are moved away afterwards.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::Write;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once, OnceLock, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use ader_config::{GitAccess, SandboxBackend};
use ader_engine::HostError;
use ader_hooks::{Violation, ViolationKind};
use ader_sandbox::{Backend, Handoff, Net, Os, Overlay, Spec, PROXY_ADDR, STATUS_FILE, SUPERVISE};
use rustix::fs::{flock, FlockOperation};

use crate::bwrap_advice::BwrapAdvice;
use crate::deny::Hidden;
use crate::exec;
use crate::git::{self, Halt};
use crate::gitconfig::{self, covers, first_below, GitPaths};
use crate::leftovers::{remove_planted, remove_tree};
use crate::net::Net as NetHosts;
use crate::offline::no_retries;
use crate::ownership;
use crate::paths::Sandbox;
use crate::refusal;
use crate::seen::SeenFiles;
use crate::stage::{self, CollectError, Home, Policy, Stop};
use crate::toolchain::Toolchains;

/// Environment variables of ader that the program may inherit. Nothing else is: not `PATH`
/// (rebuilt below), not `HOME`, and no name that could hold a secret.
const INHERITED_ENV: &[&str] = &["LANG", "LC_ALL", "LC_CTYPE", "LC_MESSAGES", "LC_COLLATE", "LC_TIME", "TZ"];
const PROXY_VARS: [&str; 4] = ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Want {
    Auto,
    Landlock,
    Bwrap,
}

/// The backend a call runs on.
#[derive(Debug, Clone)]
pub struct Chosen {
    pub backend: Backend,
    pub bwrap: Option<PathBuf>,
    /// Why this is Landlock although `auto` prefers bubblewrap.
    fallback: Option<String>,
}

/// How `exec` confines programs, and the one-time checks that the chosen ways work.
#[derive(Debug)]
pub struct SandboxRuntime {
    want: Option<Want>,
    helper: PathBuf,
    /// Programs without a sandbox start through `helper`, in a session of their own.
    own_sessions: bool,
    bwrap_path: Option<PathBuf>,
    stage_root: PathBuf,
    project_root: PathBuf,
    /// Absolute `PATH` entries outside the project, for the program's `PATH`.
    path_dirs: Vec<PathBuf>,
    pub toolchains: Toolchains,
    advice: BwrapAdvice,
    /// `allow.net` lists hosts: programs get ader's proxy as their network.
    proxy: bool,
    /// The hosts a program asks without the proxy, as `NO_PROXY` names them.
    no_proxy: &'static str,
    /// Only a sandbox can hold a program to what `allow.net` says.
    net_limited: bool,
    /// Whether programs may commit, where they can.
    git: GitAccess,
    scan_entries: usize,
    landlock_abi_cap: Option<u8>,
    landlock: OnceLock<Result<(), String>>,
    bwrap: OnceLock<Result<PathBuf, NoBwrap>>,
    /// Why `auto` took Landlock, once it did.
    fallback: OnceLock<String>,
    /// A program ran under Landlock although programs may commit.
    misses_commits: OnceLock<()>,
    /// What `git version` says, once somebody had to know.
    git_version: OnceLock<String>,
    seen: Arc<SeenFiles>,
    /// What the user has to know about programs that ran, until somebody tells them.
    notices: Arc<Mutex<Vec<String>>>,
    reclaimed: Once,
}

/// Why bubblewrap cannot be used, and what the user can do if that is about where it is.
#[derive(Debug, Clone)]
struct NoBwrap {
    why: String,
    advice: Option<String>,
}

impl From<String> for NoBwrap {
    fn from(why: String) -> Self {
        Self { why, advice: None }
    }
}

/// Whether `name` is one that [`SandboxRuntime::call_dir`] generates: `call-<pid>-<n>-<nanos>`.
fn is_job_name(name: &OsStr) -> bool {
    let Some(rest) = name.to_str().and_then(|n| n.strip_prefix("call-")) else { return false };
    let parts: Vec<&str> = rest.split('-').collect();
    parts.len() == 3 && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn violation(message: String, hint: impl Into<String>) -> Violation {
    Violation {
        kind: ViolationKind::Policy,
        rule: "sandbox".into(),
        limit: None,
        used: None,
        message,
        hint: hint.into(),
    }
}

/// The answer when `allow.net` lists hosts and nothing here can hold a program to them.
fn no_proxy(why: &str, advice: Option<&str>) -> Violation {
    let way = advice.unwrap_or("`[sandbox] backend = \"bwrap\"` or \"auto\" with bubblewrap installed");
    violation(
        format!("exec is refused: allow.net lists hosts, and programs cannot be held to them here ({why})"),
        format!(
            "A program may use the network only through ader's proxy, which needs the bubblewrap backend. Only the \
             user can change this: {way}, or an empty `net` under [allow], which leaves programs without a network."
        ),
    )
}

/// The same with the sandbox off, where an empty list would not take the network away.
fn no_net_limit() -> Violation {
    violation(
        "exec is refused: allow.net limits the network, and programs cannot be held to that here (the sandbox is \
         off)"
            .to_owned(),
        "Only the user can change this: `[sandbox] backend = \"auto\"` or \"bwrap\" with bubblewrap installed. An \
         empty `net` in the project does not help: without a sandbox a program has the whole network.",
    )
}

/// Where staged changes and job files go: outside the project, as an overlay's upper directory
/// cannot be inside its lower one.
fn default_stage_root(project_root: &Path) -> PathBuf {
    let absolute = |name: &str| env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
    let cache = absolute("XDG_CACHE_HOME").or_else(|| absolute("HOME").map(|h| h.join(".cache")));
    match cache.map(|c| c.join("ader").join("stage")) {
        Some(root) if !root.starts_with(project_root) => root,
        // A shared directory: per user, so that another user's cannot be taken over.
        _ => env::temp_dir().join(format!("ader-stage-{}", rustix::process::geteuid().as_raw())),
    }
}

/// Makes sure `root` is a private directory of this user, for both backends: created if missing,
/// never followed if it is a link, refused if somebody else owns it, then set to 0700 through
/// the descriptor that was checked.
fn ensure_stage_root(root: &Path) -> std::io::Result<OwnedFd> {
    if let Some(parent) = root.parent() {
        DirBuilder::new().recursive(true).mode(0o700).create(parent)?;
    }
    match DirBuilder::new().mode(0o700).create(root) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let flags = rustix::fs::OFlags::RDONLY
        | rustix::fs::OFlags::DIRECTORY
        | rustix::fs::OFlags::NOFOLLOW
        | rustix::fs::OFlags::CLOEXEC;
    let dir = rustix::fs::openat(rustix::fs::CWD, root, flags, rustix::fs::Mode::empty()).map_err(|e| {
        std::io::Error::other(format!("{} is not a directory of its own ({e})", root.display()))
    })?;
    let stat = rustix::fs::fstat(&dir)?;
    if stat.st_uid != rustix::process::geteuid().as_raw() {
        return Err(std::io::Error::other(format!("{} belongs to another user", root.display())));
    }
    rustix::fs::fchmod(&dir, rustix::fs::Mode::RWXU)?;
    Ok(dir)
}

impl SandboxRuntime {
    pub fn new(
        backend: SandboxBackend,
        project_root: PathBuf,
        helper: PathBuf,
        bwrap_path: Option<PathBuf>,
        path_dirs: Vec<PathBuf>,
    ) -> Self {
        let want = match backend {
            SandboxBackend::Auto => Some(Want::Auto),
            SandboxBackend::Landlock => Some(Want::Landlock),
            SandboxBackend::Bwrap => Some(Want::Bwrap),
            SandboxBackend::Off => None,
        };
        Self {
            want,
            helper,
            own_sessions: false,
            bwrap_path,
            stage_root: default_stage_root(&project_root),
            project_root,
            path_dirs,
            toolchains: Toolchains::default(),
            advice: BwrapAdvice::default(),
            proxy: false,
            no_proxy: "",
            net_limited: false,
            git: GitAccess::Read,
            scan_entries: gitconfig::SCAN_ENTRIES,
            landlock_abi_cap: None,
            landlock: OnceLock::new(),
            bwrap: OnceLock::new(),
            fallback: OnceLock::new(),
            misses_commits: OnceLock::new(),
            git_version: OnceLock::new(),
            seen: Arc::default(),
            notices: Arc::default(),
            reclaimed: Once::new(),
        }
    }

    /// With hosts in `net` programs may use the network through ader's proxy, and only through it. `emptied`: they
    /// may not use it at all, although the user's own file lists hosts. Both need a sandbox.
    #[must_use]
    pub fn with_net(mut self, net: &NetHosts, emptied: bool) -> Self {
        self.proxy = net.is_open();
        // What a program started itself. Some look for an IPv6 address as it stands in a URL. A server of this
        // machine is behind the proxy: if one is listed, the program has to ask there.
        self.no_proxy = if net.lists_loopback() { "" } else { "localhost,127.0.0.1,::1,[::1]" };
        self.net_limited = self.proxy || emptied;
        self
    }

    #[must_use]
    pub fn with_git(mut self, git: GitAccess) -> Self {
        self.git = git;
        self
    }

    #[must_use]
    pub fn with_toolchains(mut self, toolchains: Toolchains) -> Self {
        self.toolchains = toolchains;
        self
    }

    #[must_use]
    pub fn with_advice(mut self, advice: BwrapAdvice) -> Self {
        self.advice = advice;
        self
    }

    // The checks of `landlock_ready` and `bwrap_ready` are cached, so a setter that changes what they
    // look at must drop the result: it may be a failure of the old setting, or a success of it.

    pub fn set_helper(&mut self, helper: PathBuf) {
        if self.helper != helper {
            self.helper = helper;
            self.landlock.take();
            self.bwrap.take();
        }
    }

    pub fn set_own_sessions(&mut self) {
        self.own_sessions = true;
    }

    /// The helper that starts programs without a sandbox, if there is one.
    pub fn starter(&self) -> Option<&Path> {
        self.own_sessions.then_some(self.helper.as_path())
    }

    pub fn set_bwrap(&mut self, bwrap: PathBuf) {
        if self.bwrap_path.as_ref() != Some(&bwrap) {
            self.bwrap_path = Some(bwrap);
            self.bwrap.take();
        }
    }

    pub fn set_stage_root(&mut self, root: PathBuf) {
        if self.stage_root != root {
            self.stage_root = root;
            self.bwrap.take();
        }
    }

    pub fn set_scan_entries(&mut self, entries: usize) {
        self.scan_entries = entries;
    }

    /// What the conversation knows, which can have several of these one after the other.
    pub fn set_seen(&mut self, seen: Arc<SeenFiles>) {
        self.seen = seen;
    }

    pub fn take_notices(&self) -> Vec<String> {
        std::mem::take(&mut *self.notices.lock().unwrap_or_else(PoisonError::into_inner))
    }

    pub fn set_landlock_abi_cap(&mut self, abi: u8) {
        self.landlock_abi_cap = Some(abi);
    }

    /// The directories programs are looked up in.
    pub fn path_dirs(&self) -> &[PathBuf] {
        &self.path_dirs
    }

    pub fn is_off(&self) -> bool {
        self.want.is_none()
    }

    /// Called once a program was started on `chosen`: a choice for one that a budget or a rule then kept from
    /// starting is not worth a word to the user.
    pub fn started(&self, chosen: Option<&Chosen>) {
        if let Some(why) = chosen.and_then(|chosen| chosen.fallback.as_ref()) {
            self.fallback.get_or_init(|| why.clone());
        }
        if self.git == GitAccess::Commit && chosen.is_some_and(|chosen| chosen.backend == Backend::Landlock) {
            self.misses_commits.get_or_init(|| ());
        }
    }

    /// Whether a program ran where it cannot commit, although the user allows it.
    pub fn misses_commits(&self) -> bool {
        self.misses_commits.get().is_some()
    }

    /// Why programs run under Landlock although `auto` prefers bubblewrap, once one did.
    pub fn fallback(&self) -> Option<&str> {
        self.fallback.get().map(String::as_str)
    }

    /// Whether programs of `exec` have the network that `allow.net` gives them, in a sandbox.
    pub fn has_proxy(&self) -> bool {
        self.proxy
    }

    /// Whether `allow.net` says something about programs that only a sandbox can hold them to.
    pub fn is_net_limited(&self) -> bool {
        self.net_limited
    }

    fn landlock_ready(&self) -> Result<(), String> {
        self.landlock.get_or_init(|| ader_sandbox::detect_landlock(&self.helper)).clone()
    }

    fn bwrap_ready(&self) -> Result<PathBuf, NoBwrap> {
        self.bwrap
            .get_or_init(|| {
                let configured = self.bwrap_path.as_deref();
                let path = ader_sandbox::find_bwrap(configured, &self.project_root).map_err(|why| {
                    NoBwrap { why, advice: Some(self.advice.text(configured, &self.project_root)) }
                })?;
                ensure_stage_root(&self.stage_root)
                    .map(drop)
                    .map_err(|e| format!("cannot use {} for staging: {e}", self.stage_root.display()))?;
                ader_sandbox::detect_bwrap(&self.helper, &path, &self.stage_root).map_err(|why| NoBwrap {
                    why,
                    advice: self.advice.instead(configured, &path, &self.project_root),
                })?;
                Ok(path)
            })
            .clone()
    }

    /// Whether staging can enforce the configuration. It cannot give a program write access to
    /// a path without read access (an overlay is read), nor stage a single file.
    fn staging_fits(&self, sb: &Sandbox) -> Result<(), String> {
        for root in sb.write_roots() {
            if !sb.read_roots().iter().any(|r| root.starts_with(r)) {
                return Err(format!(
                    "bubblewrap cannot give a program write access to `{}` without read access (it is in \
                     allow.write but not under allow.read)",
                    sb.display(root)
                ));
            }
            if !root.exists() {
                return Err(format!(
                    "bubblewrap stages existing directories, and `{}` does not exist (create it with tools.fs.write)",
                    sb.display(root)
                ));
            }
            if !root.is_dir() {
                return Err(format!("bubblewrap stages directories, and `{}` is a file", sb.display(root)));
            }
        }
        Ok(())
    }

    /// Whether bubblewrap can change what lies in the write roots. Only their direct entries are looked at: what is deeper
    /// seldom has another owner, and a walk would take longer than many programs.
    fn owners_fit(&self, sb: &Sandbox) -> Result<(), NoBwrap> {
        for root in write_roots(sb) {
            let entries = fs::read_dir(&root).into_iter().flatten().flatten();
            let entries = entries.filter(|entry| !protected_name(&entry.file_name()));
            let found = entries.filter_map(|entry| entry.metadata().ok());
            if let Some((why, advice)) = ownership::problem(found, &sb.display(&root)) {
                return Err(NoBwrap { why, advice });
            }
        }
        Ok(())
    }

    /// The backend for this call, `None` when the sandbox is switched off. The backends are
    /// checked once by running them; if none can be used the answer is a violation, so `exec`
    /// fails closed.
    pub fn choose(&self, sb: &Sandbox) -> Result<Option<Chosen>, Violation> {
        let Some(want) = self.want else {
            return if self.net_limited { Err(no_net_limit()) } else { Ok(None) };
        };
        let mut reasons = Vec::new();
        let mut advice = None;
        if matches!(want, Want::Auto | Want::Bwrap) {
            let fits = self.staging_fits(sb).map_err(NoBwrap::from).and_then(|()| self.owners_fit(sb));
            match fits.and_then(|()| self.bwrap_ready()) {
                Ok(path) => {
                    return Ok(Some(Chosen { backend: Backend::Bwrap, bwrap: Some(path), fallback: None }))
                }
                Err(e) => {
                    reasons.push(e.why);
                    advice = e.advice;
                }
            }
        }
        if self.proxy {
            if want != Want::Bwrap {
                reasons.push("the native backend (Landlock) cannot limit the hosts of a connection".into());
            }
            return Err(no_proxy(&reasons.join("; "), advice.as_deref()));
        }
        if matches!(want, Want::Auto | Want::Landlock) {
            match self.landlock_ready() {
                Ok(()) => {
                    // bubblewrap's own message can have several lines.
                    reasons.extend(advice);
                    let fallback = (want == Want::Auto).then(|| reasons.join("; ").replace('\n', " "));
                    return Ok(Some(Chosen { backend: Backend::Landlock, bwrap: None, fallback }));
                }
                Err(e) => reasons.push(e),
            }
        }
        let first = advice.map_or(String::new(), |advice| format!("{advice}. Otherwise "));
        let file = &self.advice.file;
        // No sandbox is the last resort, not the first.
        let way = match want {
            Want::Auto => {
                format!("`backend = \"off\"` under [sandbox] in {file} runs programs without confinement")
            }
            // A project can ask for one of them itself.
            Want::Landlock | Want::Bwrap => format!(
                "`backend = \"auto\"` under [sandbox] in {file}, or in the project's ader.toml if that sets it, \
                 tries the other one, too"
            ),
        };
        Err(violation(
            format!("exec is refused: no OS sandbox can be used here ({})", reasons.join("; ")),
            format!(
                "Programs run only inside an OS sandbox: bubblewrap with user namespaces, or Linux 6.2 or newer with \
                 Landlock. Only the user can change this: {first}{way}."
            ),
        ))
    }

    /// Removes the job directories of ader processes that were killed in mid-call. A directory
    /// belongs to a live call while its owner holds the `flock` on its `lock` file (a pid alone
    /// can be reused). Only what ader itself made is touched: the full generated name, a real
    /// directory of this user, and a regular `lock` file of this user that nobody holds. A
    /// missing lock, or any error while inspecting, means "not proven": nothing is deleted.
    fn reclaim_stale(&self) {
        self.reclaimed.call_once(|| {
            let Ok(entries) = fs::read_dir(&self.stage_root) else { return };
            let me = rustix::process::geteuid().as_raw();
            for entry in entries.flatten() {
                let dir = entry.path();
                if !is_job_name(&entry.file_name()) {
                    continue;
                }
                if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir() && m.uid() == me) {
                    continue;
                }
                let lock = OpenOptions::new()
                    .read(true)
                    // Not blocking: a FIFO named `lock` must not stop the call.
                    .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
                    .open(dir.join("lock"));
                let Ok(lock) = lock else { continue };
                if !lock.metadata().is_ok_and(|m| m.is_file() && m.uid() == me) {
                    continue;
                }
                if flock(&lock, FlockOperation::NonBlockingLockExclusive).is_ok() {
                    let _ = remove_tree(&dir);
                }
            }
        });
    }

    fn call_dir(&self) -> Result<(PathBuf, File), HostError> {
        let fail = |e: std::io::Error| {
            HostError::new(format!(
                "exec: cannot create the staging directory in {}: {e}",
                self.stage_root.display()
            ))
        };
        // Checked before anything is read from it, let alone deleted.
        let root = ensure_stage_root(&self.stage_root).map_err(fail)?;
        self.reclaim_stale();
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
        // One counter for the process: two runtimes can start a call in the same tick of the clock.
        static CALLS: AtomicU64 = AtomicU64::new(0);
        let n = CALLS.fetch_add(1, Ordering::Relaxed);
        let id = format!("{}-{n}-{nanos}", std::process::id());
        // Built under a name that `reclaim_stale` ignores and renamed once the lock is held: an
        // unlocked `lock` file in a `call-` directory would look dead to another ader.
        let building = self.stage_root.join(format!("new-{id}"));
        let dir = self.stage_root.join(format!("call-{id}"));
        DirBuilder::new().mode(0o700).create(&building).map_err(fail)?;
        let made = (|| -> std::io::Result<File> {
            let lock = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(building.join("lock"))?;
            flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
            #[cfg(test)]
            if tests::FAIL_SETUP.with(std::cell::Cell::get) {
                return Err(std::io::Error::other("injected setup failure"));
            }
            fs::rename(&building, &dir)?;
            Ok(lock)
        })();
        match made {
            // Without a link in its name: bubblewrap cannot mount behind one it makes for the program.
            Ok(lock) => Ok((dir.canonicalize().unwrap_or(dir), lock)),
            Err(e) => {
                // Only the directory just made, through the checked stage-root descriptor.
                let _ = rustix::fs::unlinkat(&root, format!("new-{id}/lock"), rustix::fs::AtFlags::empty());
                let _ = rustix::fs::unlinkat(&root, format!("new-{id}"), rustix::fs::AtFlags::REMOVEDIR);
                Err(fail(e))
            }
        }
    }

    /// An empty directory for a program that must not start in the project.
    pub fn own_dir(&self) -> Result<OwnDir, HostError> {
        let (dir, lock) = self.call_dir()?;
        let own = OwnDir { cwd: dir.join("cwd"), dir, _lock: lock };
        let made = DirBuilder::new().mode(0o700).create(&own.cwd).and_then(|()| own.cwd.canonicalize());
        let fail = |why: String| {
            HostError::new(format!("exec: cannot give the program a directory of its own: {why}"))
        };
        let real = made.map_err(|e| fail(e.to_string()))?;
        // The cache directory can be a link, and a project can hold everything.
        if real.starts_with(&self.project_root) {
            return Err(fail(format!("{} is inside the project", real.display())));
        }
        Ok(own)
    }

    /// Creates the call's private directory, with the job description and the scratch
    /// directory in it, and the plan for what happens afterwards. All of it disappears with the
    /// returned [`Job`].
    pub fn prepare(&self, sb: &Sandbox, chosen: &Chosen, run: &Run<'_>) -> Result<Job, HostError> {
        let (dir, lock) = self.call_dir()?;
        let mut job = Job {
            dir,
            lock,
            command: None,
            plan: Plan::Native(Native::default()),
            handoff: None,
            running: false,
            applied: false,
            sb: sb.clone(),
            commits: Commits::Off,
            hidden: run.hidden.all().cloned().collect(),
            cwd: run.cwd.to_owned(),
            notices: self.notices.clone(),
        };
        let fail = |what: &str, e: &dyn std::fmt::Display| {
            HostError::new(format!("exec: cannot prepare the sandbox ({what}: {e})"))
        };
        let scratch = job.scratch();
        DirBuilder::new().mode(0o700).create(&scratch).map_err(|e| fail("scratch directory", &e))?;

        let mut spec = Spec {
            backend: chosen.backend,
            bwrap: chosen.bwrap.as_deref().map(Os::new),
            program: Os::new(run.program),
            argv0: run.argv0.to_owned(),
            args: run.args.to_vec(),
            cwd: Os::new(run.cwd),
            env: self.environment(&scratch, run),
            read: self.toolchains.read(sb).iter().map(Os::new).collect(),
            links: self.toolchains.links().iter().map(|(link, to)| (Os::new(link), Os::new(to))).collect(),
            write: Vec::new(),
            write_dirs: HashSet::new(),
            overlays: Vec::new(),
            views: Vec::new(),
            read_only: Vec::new(),
            hidden: Vec::new(),
            scratch: Os::new(&scratch),
            net: Net::None,
            landlock_abi_cap: self.landlock_abi_cap,
        };
        if let Some(dir) = run.hidden.around(run.cwd) {
            return Err(denied(format!(
                "exec is refused: the program would start in `{}`, which is denied or cannot be searched for denied files",
                sb.display(dir)
            )));
        }
        let mut masks = Masks { dir: &job.dir, made: BTreeSet::new() };
        let mut roots = write_roots(sb);
        // A repository outside the write-root walk can name a write root, too.
        let mut indexed = gitconfig::indexed(sb, &[], None)?.into_paths();
        let may_commit = run.git && self.git == GitAccess::Commit;
        match chosen.backend {
            Backend::Landlock => {
                if may_commit {
                    job.commits = Commits::Impossible(
                        "commits need bubblewrap, and this program ran without it".into(),
                    );
                }
                // Before the scan: a `.ader` that appears during the call is taken for one the program
                // planted. The first spill of a host whose state was not set up would be that. A state
                // directory that cannot be had (a link, a file) is left to the scan, which protects it.
                let _ = ader_hooks::state_dir(sb.root());
                // Not to be written either, so nothing above them is granted as a whole.
                indexed.dirs.extend(run.hidden.dirs.iter().cloned());
                indexed.files.extend(run.hidden.files.iter().chain(&run.hidden.links).cloned());
                let real = run.hidden.files.iter().chain(&run.hidden.dirs);
                spec.hidden = real.map(|path| (Os::new(path), Os::new(""))).collect();
                let found = settled_scan(sb, &mut roots, self.scan_entries, true, indexed);
                let closed = || Some(gitconfig::how_to_open(sb, &sb.git.closed()?));
                if let Some(why) = found.incomplete.or_else(closed) {
                    return Err(violation(
                        format!("exec is refused: the native sandbox cannot be used for this project ({why})"),
                        "The native sandbox grants write access per directory: it must find every protected path first, \
                         and cannot stop a program from changing a file through a hard link that lies outside allow.write. \
                         Use the bubblewrap backend, or narrow allow.write.",
                    )
                    .into());
                }
                spec.write = found.grants.iter().map(Os::new).collect();
                spec.write_dirs = found.dirs.into_keys().collect();
                job.plan = Plan::Native(Native { roots, dirs: spec.write_dirs.clone() });
            }
            Backend::Bwrap => {
                for root in &roots {
                    // A write root that does not exist yet is created, so that it can be staged.
                    if !root.exists() {
                        fs::create_dir_all(root).map_err(|e| fail("write root", &e))?;
                    }
                }
                // This walk only adds read-only mounts. The batch is checked at apply even
                // when the walk could not list every directory or ran out of entries.
                let mut found = settled_scan(sb, &mut roots, 100_000, false, GitPaths::default());
                if let Some(why) = &found.git.incomplete {
                    return Err(gitconfig::refused(why).into());
                }
                // Check these targets at apply, including ones that don't exist to bind yet.
                found.independent.extend(indexed.dirs);
                found.independent.extend(indexed.files);
                found.git.crossed.extend(indexed.crossed);
                let (files, dirs) = (&run.hidden.files, &run.hidden.dirs);
                if files.len() + dirs.len() > MAX_HIDDEN {
                    return Err(denied(format!(
                        "exec is refused: more than {MAX_HIDDEN} denied files and folders would have to be kept from the program"
                    )));
                }
                let (mut repos, mut signs) = (None, false);
                if may_commit {
                    match self.repositories(sb, chosen, &job.dir) {
                        Ok((found, settings, runner)) => {
                            signs = settings.signs;
                            let config = scratch.join(".gitconfig");
                            git::write(&config, &settings, &found).map_err(|e| fail("Git settings", &e))?;
                            let vars = git::environment(&config, self.toolchains.env());
                            spec.env.extend(vars.iter().map(|(k, v)| (Os::new(k), Os::new(v))));
                            spec.read.extend(settings.files.iter().map(Os::new));
                            repos = Some((found, runner));
                            job.commits = Commits::On;
                        }
                        Err(why) => job.commits = Commits::Impossible(why),
                    }
                }
                // Only what lies in a write root is mounted again, read-only, over its overlay: that
                // is readable already. Anything else would widen what the program may read.
                let protected = found
                    .protected
                    .iter()
                    // A bind follows a symbolic link and would cover unrelated target files.
                    .filter(|p| roots.iter().any(|r| p.starts_with(r)) && !p.is_symlink());
                spec.read_only = match &repos {
                    Some((repos, _)) => {
                        git::read_only(repos, protected.map(PathBuf::as_path)).iter().map(Os::new).collect()
                    }
                    None => protected.map(Os::new).collect(),
                };
                let (mut covers, mut covered) = (Vec::new(), Vec::new());
                if repos.is_some() {
                    covers.extend((0..roots.len()).map(|i| Cover::new(job.dir.join(format!("cover-{i}")))));
                }
                for (path, dir) in files.iter().map(|p| (p, false)).chain(dirs.iter().map(|p| (p, true))) {
                    // What is mounted read-only lies over the overlay.
                    let open = !spec.read_only.iter().any(|fixed| path.starts_with(fixed.to_path()));
                    let around = |(root, _): &(&PathBuf, &mut Cover)| path.starts_with(root) && path != *root;
                    let inner = roots.iter().zip(&mut covers).filter(|_| open).filter(around);
                    if let Some((root, cover)) = inner.max_by_key(|(root, _)| root.components().count()) {
                        let inside = path.strip_prefix(root).unwrap_or(path);
                        if cover.add(root, inside, dir).map_err(|e| fail("denied files", &e))? {
                            covered.push(path.clone());
                            continue;
                        }
                    }
                    let mask = masks.get(dir).map_err(|e| fail("denied files", &e))?;
                    spec.hidden.push((Os::new(path), Os::new(mask)));
                }
                let mut stage = |dest: &Path,
                                 name: &str,
                                 cover: Option<&Cover>|
                 -> Result<PathBuf, HostError> {
                    let (upper, work) =
                        (job.dir.join(format!("upper-{name}")), job.dir.join(format!("work-{name}")));
                    for d in [&upper, &work] {
                        DirBuilder::new().mode(0o700).create(d).map_err(|e| fail("overlay directory", &e))?;
                    }
                    // The overlay's root shows the mode of its upper directory: start from the live one, so
                    // that a difference at the end is the program's own change.
                    let live = fs::symlink_metadata(dest).map_err(|e| fail("write root", &e))?;
                    fs::set_permissions(&upper, fs::Permissions::from_mode(live.mode() & 0o7777))
                        .map_err(|e| fail("overlay directory", &e))?;
                    spec.overlays.push(Overlay {
                        dest: Os::new(dest),
                        cover: cover.filter(|cover| cover.used()).map(|cover| Os::new(&cover.dir)),
                        upper: Os::new(&upper),
                        work: Os::new(&work),
                    });
                    Ok(upper)
                };
                let mut staged = Vec::new();
                for (i, dest) in roots.iter().enumerate() {
                    if let Some(cover) = covers.get(i) {
                        cover.finish().map_err(|e| fail("denied files", &e))?;
                    }
                    staged.push((dest.clone(), stage(dest, &i.to_string(), covers.get(i))?));
                }
                let git = match repos {
                    Some((mut repos, runner)) => {
                        let upper = stage(&repos.top, "git", None)?;
                        repos.keep(&job.dir).map_err(|e| fail("the index of the repository", &e))?;
                        let why = git::log_message(run.argv0, run.args);
                        let (files, seen) = (staged.clone(), self.seen.clone());
                        Some(git::Staged { repos, upper, files, runner, why, signs, seen })
                    }
                    None => None,
                };
                let before = stage::Before::now(sb.root(), &job.dir, &roots, found.listed)
                    .map_err(|e| fail("filesystem clock", &e))?;
                let (protected, crossed) = (found.independent, found.git.crossed);
                let overlays = staged;
                let hidden = run.hidden.all().cloned().collect();
                let hidden_dirs = run.hidden.dirs.clone();
                job.plan = Plan::Staged(Box::new(Staged {
                    overlays,
                    protected,
                    crossed,
                    hidden,
                    hidden_dirs,
                    covered,
                    before,
                    git,
                }));
            }
        }
        if self.proxy && run.proxy {
            let handoff = Handoff::bind(&job.dir).map_err(|e| fail("network proxy", &e))?;
            spec.net = Net::Proxy { handoff: Os::new(handoff.path()) };
            let proxy = format!("http://{PROXY_ADDR}");
            spec.env.extend(PROXY_VARS.iter().map(|name| (Os::new(name), Os::new(&proxy))));
            spec.env.extend(["NO_PROXY", "no_proxy"].map(|name| (Os::new(name), Os::new(self.no_proxy))));
            job.handoff = Some(handoff);
        }
        let spec_file = job.dir.join("job.json");
        let text = serde_json::to_vec(&spec).map_err(|e| fail("job description", &e))?;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&spec_file)
            .and_then(|mut f| f.write_all(&text))
            .map_err(|e| fail("job description", &e))?;
        let mut command = Command::new(&self.helper);
        command.arg(SUPERVISE).arg(&spec_file).env_clear();
        job.command = Some(command);
        Ok(job)
    }

    /// The repository programs may commit to, with what they get of the user's settings, or why they cannot.
    fn repositories(
        &self,
        sb: &Sandbox,
        chosen: &Chosen,
        job: &Path,
    ) -> Result<(git::Repositories, git::UserSettings, git::Runner), String> {
        let repos = git::Repositories::find(sb).map_err(|unusable| unusable.why().to_owned())?;
        let settings = git::UserSettings::read(&repos.all[0].own, &|name| env::var_os(name))?;
        let home = env::var_os("HOME").filter(|home| !home.is_empty()).map(PathBuf::from);
        // What a call shows them besides.
        let also: Vec<&Path> =
            [&repos.top].into_iter().chain(&settings.files).map(PathBuf::as_path).collect();
        let hidden = |path: &Path| self.toolchains.hidden(sb, Backend::Bwrap, path, &also);
        if let Some(why) = git::unseen(&repos, &settings, home.as_deref(), &hidden) {
            return Err(why);
        }
        let program = exec::resolve_programs(&["git".to_owned()], &self.path_dirs, sb.root()).remove(0).path;
        let committer = |name: &str| name == "GIT_COMMITTER_NAME" || name == "GIT_COMMITTER_EMAIL";
        let given = self.toolchains.env().iter().filter(|(name, _)| committer(name));
        let mut env: Vec<(OsString, OsString)> = given.map(|(k, v)| (k.into(), v.into())).collect();
        env.extend(env::join_paths(&self.path_dirs).map(|path| ("PATH".into(), path)));
        let runner = git::Runner {
            helper: self.helper.clone(),
            bwrap: chosen.bwrap.clone().ok_or("there is no bubblewrap")?,
            git: program.ok_or("`git` was not found on PATH")?,
            read: self
                .toolchains
                .programs()
                .into_iter()
                .chain(settings.files.iter().cloned())
                .chain(repos.linked())
                .collect(),
            links: self.toolchains.links().iter().map(|(link, to)| (link.clone(), to.clone())).collect(),
            env,
            identity: settings.identity(),
            hooks: repos.hooks(),
            dir: job.join("git"),
        };
        let version = match self.git_version.get() {
            Some(version) => version,
            None => {
                let version = git::version::ask(&runner, &repos.top)?;
                self.git_version.get_or_init(|| version)
            }
        };
        git::version::check(version)?;
        Ok((repos, settings, runner))
    }

    fn environment(&self, scratch: &Path, run: &Run<'_>) -> Vec<(Os, Os)> {
        let mut vars: Vec<(OsString, OsString)> = Vec::new();
        if let Ok(path) = env::join_paths(&self.path_dirs) {
            vars.push(("PATH".into(), path));
        }
        // Writable and private to the call; `~/.gitconfig` and other dot files are not seen.
        vars.push(("HOME".into(), scratch.into()));
        vars.push(("TMPDIR".into(), scratch.into()));
        vars.push(("TERM".into(), "dumb".into()));
        for name in INHERITED_ENV {
            if let Some(value) = env::var_os(name) {
                vars.push(((*name).into(), value));
            }
        }
        // Later ones win where the environment is set.
        let given = || self.toolchains.env().iter().chain(run.env);
        if !(self.proxy && run.proxy) {
            // They take the names in either case.
            let own = |name: &str| given().any(|(given, _)| given.eq_ignore_ascii_case(name));
            vars.extend(
                no_retries().into_iter().filter(|name| !own(name)).map(|name| (name.into(), "0".into())),
            );
        }
        vars.extend(given().map(|(name, value)| (name.into(), value.into())));
        vars.iter().map(|(k, v)| (Os::new(k), Os::new(v))).collect()
    }
}

/// Whether `path` is protected itself or lies inside a protected path. What is protected below
/// it does not count: such a root stays, and only that part stays unwritable.
fn protected_itself(sb: &Sandbox, path: &Path) -> bool {
    if sb.protected_inside(path) {
        return true;
    }
    gitconfig::collect_for(sb, path, &|name| env::var_os(name)).hold(path)
}

/// The write roots a backend works with: those that are not protected themselves, without
/// roots that lie inside another one. A root inside a directory that the global lookup only walks
/// through stays: the enclosing grant does not reach into that directory (it is not entered), so
/// the nested one is the only way to write there.
fn write_roots(sb: &Sandbox) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = sb
        .write_roots()
        .iter()
        .filter(|r| sb.root().starts_with(r) || !protected_itself(sb, r))
        .cloned()
        .collect();
    roots.sort();
    roots.dedup();
    let all = roots.clone();
    let transit: Vec<&Path> = sb.lookup_dirs().collect();
    let reached_only_through = |r: &PathBuf, other: &PathBuf| {
        transit.iter().any(|d| *d != other.as_path() && d.starts_with(other) && r.starts_with(d))
    };
    roots.retain(|r| {
        !all.iter().any(|other| other != r && r.starts_with(other) && !reached_only_through(r, other))
    });
    roots
}

/// Scans `roots`, then drops the nested roots that a protection overrides and scans again. A nested
/// root is kept by [`write_roots`] only because the directory above it is protected for the global
/// lookup alone. Where something else is protected at the nested root, above it, or between it and
/// the root that encloses it (a git hooks directory, say), that protection wins: the grant of the
/// enclosing root never reached into it, so the nested root would be the only way to write there.
fn settled_scan(
    sb: &Sandbox,
    roots: &mut Vec<PathBuf>,
    budget: usize,
    check_links: bool,
    outside: GitPaths,
) -> Scan {
    let found = scan_after(sb, roots, budget, check_links, outside, None);
    let all = roots.clone();
    let overridden = |r: &PathBuf| {
        all.iter().any(|outer| outer != r && r.starts_with(outer)) && covers(&found.independent, r)
    };
    if !roots.iter().any(overridden) {
        return found;
    }
    roots.retain(|r| !overridden(r));
    scan_after(sb, roots, budget, check_links, GitPaths::default(), Some(&found))
}

/// The program of one call.
pub struct Run<'a> {
    pub program: &'a Path,
    pub argv0: &'a str,
    pub args: &'a [String],
    pub cwd: &'a Path,
    /// Added to the environment every program gets; a name that is there already is replaced.
    pub env: &'a [(String, String)],
    /// Whether somebody will run the proxy for it, see [`Job::take_handoff`]. If not, it has no network.
    pub proxy: bool,
    /// Whether it may commit, if the user allows that.
    pub git: bool,
    /// What it must not see.
    pub hidden: &'a Hidden,
}

/// How many denied files and folders bubblewrap can cover: each takes three of its at most 9,000 arguments.
const MAX_HIDDEN: usize = 2000;

/// What a program finds in the place of something denied, made in the directory of the call when it is needed. Nobody can
/// open it. An empty file would be taken for the real one: `cp`, `rsync --delete` and Git would pass its emptiness on.
struct Masks<'a> {
    dir: &'a Path,
    made: BTreeSet<PathBuf>,
}

impl Masks<'_> {
    fn get(&mut self, dir: bool) -> std::io::Result<PathBuf> {
        let path = self.dir.join(if dir { "denied-dir" } else { "denied-file" });
        if self.made.insert(path.clone()) {
            if dir {
                DirBuilder::new().mode(0o700).create(&path)?;
            } else {
                OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?;
            }
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000))?;
        }
        Ok(path)
    }
}

/// Why a change to something denied is refused.
pub(crate) const DENIED: &str = "denied by the user's settings";
/// What to do then.
pub(crate) const INSTEAD: &str =
    "Programs, Git included, may not change, replace or remove what the user denied. A switch, merge or reset that does so is \
     for the user: say so in your answer.";

/// Stands in for what is denied in one write root, as a layer of its overlay. Unlike a mount it can be replaced and removed:
/// Git goes on when it cannot do that, or stops with half of its work done. So it does all of it, and the call is refused
/// afterwards.
struct Cover {
    dir: PathBuf,
    /// The directories on the way, in the order they were made, with what they are like in the project.
    on_the_way: Vec<(PathBuf, fs::Metadata)>,
}

impl Cover {
    fn new(dir: PathBuf) -> Self {
        Self { dir, on_the_way: Vec::new() }
    }

    fn used(&self) -> bool {
        self.dir.exists()
    }

    /// Covers `inside` of `root`. `false` if that is not possible: the directories on the way have to look as they do in
    /// the project, and a directory needs a mark that the file system may not have.
    fn add(&mut self, root: &Path, inside: &Path, dir: bool) -> std::io::Result<bool> {
        let own = (rustix::process::geteuid().as_raw(), rustix::process::getegid().as_raw());
        let mut missing = Vec::new();
        for above in inside.ancestors().skip(1).filter(|above| !above.as_os_str().is_empty()) {
            if self.dir.join(above).exists() {
                break;
            }
            let meta = fs::symlink_metadata(root.join(above))?;
            if (meta.uid(), meta.gid()) != own {
                return Ok(false);
            }
            missing.push((self.dir.join(above), meta));
        }
        let new = || {
            let mut builder = DirBuilder::new();
            builder.mode(0o700);
            builder
        };
        new().recursive(true).create(&self.dir)?;
        for (path, meta) in missing.into_iter().rev() {
            new().create(&path)?;
            self.on_the_way.push((path, meta));
        }
        let path = self.dir.join(inside);
        if dir {
            new().create(&path)?;
            // Without it the real content would show through as soon as a program opened the directory.
            let mark =
                rustix::fs::setxattr(&path, "user.overlay.opaque", b"y", rustix::fs::XattrFlags::empty());
            if mark.is_err() {
                fs::remove_dir(&path)?;
                return Ok(false);
            }
        } else {
            OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?;
        }
        // Git stops at a directory where it cannot look for a name. It finds none in this one, and nobody can list it.
        fs::set_permissions(&path, fs::Permissions::from_mode(if dir { 0o300 } else { 0o000 }))?;
        Ok(true)
    }

    /// Gives the directories on the way the modes and times they have in the project.
    fn finish(&self) -> std::io::Result<()> {
        for (path, meta) in self.on_the_way.iter().rev() {
            let times = fs::FileTimes::new().set_modified(meta.modified()?).set_accessed(meta.accessed()?);
            File::open(path)?.set_times(times)?;
            fs::set_permissions(path, fs::Permissions::from_mode(meta.mode() & 0o7777))?;
        }
        Ok(())
    }
}

fn denied(message: String) -> HostError {
    Violation {
        kind: ViolationKind::Deny,
        rule: "hooks.deny".into(),
        limit: None,
        used: None,
        message,
        hint: "Only the user can change this, with `deny` under [hooks], and with `env_files` under [allow] in the global \
               ader.toml."
            .into(),
    }
    .into()
}

struct Staged {
    /// What was denied when the program started.
    hidden: BTreeSet<PathBuf>,
    hidden_dirs: BTreeSet<PathBuf>,
    /// Those of it that a [`Cover`] stood in for.
    covered: Vec<PathBuf>,
    overlays: Vec<(PathBuf, PathBuf)>,
    protected: BTreeSet<PathBuf>,
    crossed: BTreeSet<PathBuf>,
    before: stage::Before,
    git: Option<git::Staged>,
}

/// Whether the program can commit.
enum Commits {
    /// The user does not allow it, or it is none of the programs that may.
    Off,
    On,
    /// Why it cannot although the user allows it.
    Impossible(String),
}

enum Plan {
    Staged(Box<Staged>),
    Native(Native),
}

/// What a program that works directly in the write roots can write to.
#[derive(Debug, Default)]
// Only the search afterwards reads it, and other systems have none.
#[cfg_attr(not(any(target_os = "linux", target_os = "android")), allow(dead_code))]
pub struct Native {
    pub roots: Vec<PathBuf>,
    /// Device and inode of the directories it was given, each with everything in it. No protected name was in there. Their
    /// paths say nothing: a right goes with a directory that somebody moves, and what comes in its place has none.
    pub dirs: HashSet<(u64, u64)>,
}

/// What came of a call's changes.
#[derive(Debug, Default)]
pub struct Outcome {
    /// Staged changes applied to the project.
    pub applied: usize,
    /// The command's time limit passed while its changes were being checked or prepared, so none
    /// were applied.
    pub timed_out: bool,
    /// Staged changes thrown away because the call did not end normally, or somebody else changed the same
    /// places.
    pub discarded: usize,
    /// What somebody else changed, if that is why. For a server this is an error, because its answer has no
    /// `sandbox_hint`.
    pub conflict: Option<String>,
    pub hint: Option<String>,
    /// The references that moved, for the audit log.
    pub refs: Vec<git::Moved>,
}

/// One sandboxed call: its private directory (removed on drop) and what to do afterwards.
/// See [`SandboxRuntime::own_dir`]. Removed when it is dropped.
pub struct OwnDir {
    pub cwd: PathBuf,
    dir: PathBuf,
    /// As in [`Job`].
    _lock: File,
}

impl Drop for OwnDir {
    fn drop(&mut self) {
        let _ = remove_tree(&self.dir);
    }
}

pub struct Job {
    dir: PathBuf,
    /// Held for the life of the call: a directory whose lock is free belongs to a dead ader
    /// and is reclaimed by the next call.
    lock: File,
    command: Option<Command>,
    plan: Plan,
    /// The program's network: where the sandbox passes the proxy's listener out.
    handoff: Option<Handoff>,
    /// Whether a program may have been started that was not cleaned up after.
    running: bool,
    /// Whether staged changes were applied, or applying them failed.
    applied: bool,
    sb: Sandbox,
    commits: Commits,
    /// What was kept from the program.
    hidden: BTreeSet<PathBuf>,
    /// Where it started.
    cwd: PathBuf,
    notices: Arc<Mutex<Vec<String>>>,
}

impl Job {
    /// Only the supervisor can write this byte, after reaping the whole sandbox. The lock
    /// belongs to this job and stays held by the host independently of the supervisor.
    pub fn reaped_code(&self) -> Option<u8> {
        use std::os::unix::fs::FileExt;
        if !matches!(self.plan, Plan::Staged(_)) {
            return None;
        }
        let mut code = [0];
        (self.lock.read_at(&mut code, 0).ok()? == 1).then_some(code[0])
    }

    pub fn command(&mut self) -> Command {
        self.running = true;
        self.command.take().unwrap_or_else(|| Command::new("false"))
    }

    pub fn take_handoff(&mut self) -> Option<Handoff> {
        self.handoff.take()
    }

    /// Why the supervisor says the call failed (cleanup incomplete and the like), from the
    /// status file it writes next to the job description: separate from the program's stderr.
    pub fn supervisor_report(&self) -> Option<String> {
        let text = fs::read_to_string(self.dir.join(STATUS_FILE)).ok()?;
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_owned())
    }

    /// Deletes the job description, which holds the program's environment. Only once the program runs: the
    /// helper reads the file twice on the way there.
    pub fn forget_description(&self) {
        let _ = fs::remove_file(self.dir.join("job.json"));
    }

    /// Whether the running program may have changed something since the job was prepared. Staged: a
    /// look at the upper directories, which hold an entry for every change. Native: always, as nothing
    /// short of `finish` can tell.
    pub fn touched(&self) -> bool {
        let Plan::Staged(staged) = &self.plan else { return true };
        let Staged { overlays, git, .. } = &**staged;
        let mode = |path: &Path| fs::symlink_metadata(path).map(|m| m.mode()).ok();
        let changed = overlays.iter().any(|(live, upper)| {
            mode(live) != mode(upper)
                || fs::read_dir(upper).map_or(true, |mut entries| entries.next().is_some())
        });
        changed || git.as_ref().is_some_and(git::Staged::touched)
    }

    /// Whether the call may have changed the project so far. Staged: not before [`Job::finish`] applies something.
    /// Native: always, as the program works in place.
    pub fn changed_project(&self) -> bool {
        self.applied || matches!(self.plan, Plan::Native(_))
    }

    /// What to say of a refusal the program reported before it ended with `code`.
    pub fn refusal_hint(&self, code: Option<i32>, stderr: &[u8]) -> Option<String> {
        let git = match &self.commits {
            Commits::Off => refusal::Git::Read,
            Commits::On => refusal::Git::Commit,
            Commits::Impossible(why) => refusal::Git::NoCommit(why),
        };
        let refused = refusal::hint(matches!(self.plan, Plan::Native(_)), git, code, stderr);
        let named = refusal::denied_file(&self.hidden, &self.cwd, code, stderr);
        let hints = [refused, named.map(|path| refusal::is_denied(&self.sb.display(path)))];
        hints.into_iter().flatten().reduce(|a, b| a + " " + &b)
    }

    /// Why the program could not commit although the user allows it.
    pub fn no_commit_hint(&self) -> Option<String> {
        match &self.commits {
            Commits::Impossible(why) => Some(refusal::no_commit(why)),
            _ => None,
        }
    }

    /// After the program is gone, whichever way the call ended. Staged: checks every change
    /// against the protected-path policy and applies all or none (`apply` false: none, counted
    /// as discarded). Native: moves protected names away that the program managed to create.
    /// `code` and `stderr` are for the hint; `alive` says when to give up.
    pub fn finish(
        &mut self,
        apply: bool,
        code: Option<i32>,
        stderr: &[u8],
        alive: &(dyn Fn() -> Result<(), Stop> + Sync),
    ) -> Result<Outcome, HostError> {
        self.running = false;
        let hint = self.refusal_hint(code, stderr);
        match &self.plan {
            Plan::Staged(plan) => {
                let mut outcome = finish_staged(&self.sb, plan, &self.dir, apply, alive, &mut self.applied)?;
                outcome.hint = [outcome.hint, hint].into_iter().flatten().reduce(|a, b| a + " " + &b);
                Ok(outcome)
            }
            Plan::Native(given) => {
                self.clean_up(given)?;
                Ok(Outcome { hint, ..Outcome::default() })
            }
        }
    }

    /// The program's own directory: its `HOME` and `TMPDIR`.
    fn scratch(&self) -> PathBuf {
        self.dir.join("scratch")
    }

    /// Moves protected names away that are new.
    fn clean_up(&self, given: &Native) -> Result<(), HostError> {
        let planted = remove_planted(&self.sb, given, &self.scratch());
        let Some((notice, error)) = report(&self.sb, planted) else { return Ok(()) };
        self.notices.lock().unwrap_or_else(PoisonError::into_inner).push(notice);
        Err(error)
    }
}

/// What to say of protected names that were new after a program: to the user, and to the script. The script is told that
/// its program made them. Only the user can know if it was somebody else.
fn report(sb: &Sandbox, planted: Planted) -> Option<(String, HostError)> {
    let Planted { kept, removed, count, list: file, in_place, doubts, incomplete } = planted;
    if count == 0 && incomplete.is_none() {
        return None;
    }
    let found: Vec<_> = kept.into_iter().chain(removed).collect();
    let list = stage::list_first(sb, &found, count);
    let mut notice = Vec::new();
    if count > 0 {
        notice.push(format!("protected names appeared in the project while a program ran: {list}."));
    }
    if let Some(file) = &file {
        notice.push(format!(
            "`{}` says where to find what was moved, and how to get it back if it is yours.",
            sb.display(file)
        ));
    }
    if in_place {
        let them = if file.is_some() { "the others" } else { "them" };
        notice.push(format!(
            "If one of {them} is yours, check it before you rename it back or open it (docs/sandbox.md)."
        ));
    }
    notice.extend(doubts);
    if let Some(why) = &incomplete {
        notice.push(format!(
            "ader cannot search the whole project for what a program may have planted ({why}). Check it by hand."
        ));
    }
    let error = match incomplete {
        Some(mut why) => {
            if count > 0 {
                why += &format!("; protected paths that were found nevertheless: {list}");
            }
            let what = "the project cannot be searched for protected paths the program may have created";
            violation(format!("{what} ({why})"), "Check the project by hand.").into()
        }
        None => protected_violation(
            format!("the program created protected paths, which are not allowed: {list}"),
            &format!(
                "`.git`, `.ader`, `ader.toml`, `commondir`, `gitdir` and entries named `HEAD` cannot be created by a \
                 program, whatever the case of their letters. Under the native sandbox this is detected after the call, and \
                 ader moves them out of the way if it can. The same goes for directories that are nested too deep to be \
                 searched (more than {MAX_DEPTH} levels, or a path of more than {MAX_PATH} bytes)."
            ),
        ),
    };
    Some((notice.join(" "), error))
}

impl Drop for Job {
    fn drop(&mut self) {
        // A call that ended without `finish` (cancelled, an error on the way) must not leave
        // what the program planted either.
        if self.running {
            if let Plan::Native(given) = &self.plan {
                let _ = self.clean_up(given);
            }
        }
        let _ = remove_tree(&self.dir);
    }
}

/// The protected names that were new after a program.
#[derive(Debug, Default)]
pub struct Planted {
    /// The first ones that are still there, with the reason.
    pub kept: Vec<(PathBuf, String)>,
    /// The first ones that are not, with what became of them.
    pub removed: Vec<(PathBuf, String)>,
    pub count: usize,
    /// The file that says where to find those that were moved.
    pub list: Option<PathBuf>,
    /// Whether some of them could not be moved.
    pub in_place: bool,
    /// What the user has to know about the place where they are now.
    pub doubts: Vec<String>,
    /// Why there can be more of them.
    pub incomplete: Option<String>,
}

fn protected_violation(message: String, hint: &str) -> HostError {
    Violation {
        kind: ViolationKind::Policy,
        rule: "protected".into(),
        limit: None,
        used: None,
        message,
        hint: hint.into(),
    }
    .into()
}

fn finish_staged(
    sb: &Sandbox,
    plan: &Staged,
    job_dir: &Path,
    apply: bool,
    alive: &(dyn Fn() -> Result<(), Stop> + Sync),
    touched: &mut bool,
) -> Result<Outcome, HostError> {
    let Staged { overlays, protected, crossed, hidden, hidden_dirs, covered, before, git } = plan;
    let not_applied = |why: &str| {
        HostError::new(format!(
            "exec: the program's changes were NOT applied ({why}); nothing was changed in the project"
        ))
    };
    // The command's own timeout is a result (`timed_out`), like a program that was killed for it;
    // a cancel or the script's limit ends the whole call. Either way nothing was applied.
    let stopped = |stop: Stop, discarded: usize| match stop {
        Stop::CommandTimeout => Ok(Outcome { discarded, timed_out: true, ..Outcome::default() }),
        other => Err(not_applied(&other.to_string())),
    };
    let mut changes = Vec::new();
    let mut refused: Vec<(PathBuf, String)> = Vec::new();
    // Whatever a program did to a stand-in counts, also if it looks like the real one now.
    for path in covered {
        let root = overlays.iter().filter(|(dest, _)| path.starts_with(dest));
        let root = root.max_by_key(|(dest, _)| dest.components().count());
        let left = root.and_then(|(dest, upper)| Some(upper.join(path.strip_prefix(dest).ok()?)));
        let Some((left, meta)) = left.and_then(|left| Some((left.clone(), fs::symlink_metadata(left).ok()?)))
        else {
            continue;
        };
        refused.push((path.clone(), DENIED.into()));
        if meta.is_dir() {
            // It is still closed as the stand-in was, and what is in it has to be read.
            fs::set_permissions(&left, fs::Permissions::from_mode(0o700))
                .map_err(|e| HostError::new(format!("exec: cannot read the staged changes: {e}")))?;
        }
    }
    // A call that is discarded anyway has no use for the clock.
    let never = || Ok(());
    for (dest, upper) in overlays {
        match stage::collect(dest, upper, before, if apply { alive } else { &never }) {
            Ok(found) => {
                refused.extend(found.unsupported);
                changes.extend(found.changes);
            }
            Err(CollectError::Stop(stop)) => return stopped(stop, 0),
            Err(CollectError::Io(e)) => {
                return Err(HostError::new(format!("exec: cannot read the staged changes: {e}")))
            }
        }
    }
    let in_git = usize::from(git.as_ref().is_some_and(git::Staged::touched));
    let top = changes.iter().filter(|c| !c.inside).count() + in_git;
    if !apply {
        return Ok(Outcome { discarded: top + refused.len(), ..Outcome::default() });
    }
    let roots: Vec<PathBuf> = overlays.iter().map(|(d, _)| d.clone()).collect();
    let policy = Policy::new(sb, &roots, protected, crossed, alive);
    for change in &changes {
        // A link with a denied name cannot be covered, and neither can one be kept in a directory that is removed.
        let removes = matches!(change.kind, stage::Kind::Whiteout) || change.replaces;
        if covers(hidden, &change.path) || (removes && first_below(hidden, &change.path).is_some()) {
            refused.push((change.path.clone(), DENIED.into()));
            continue;
        }
        match policy.refuse(change) {
            Ok(Some(why)) => refused.push((change.path.clone(), why)),
            // A missing parent has no live subtree to check for removal. A new symlink there
            // could redirect a sibling repository's hooks to files from the same batch.
            Ok(None)
                if matches!(change.kind, stage::Kind::Symlink(_))
                    && first_below(protected, &change.path).is_some() =>
            {
                refused.push((change.path.clone(), "would redirect a protected path".into()));
            }
            Ok(None) => {}
            Err(stop) => return stopped(stop, top),
        }
    }
    // The way out, as far as the rules for the project do not say it.
    let mut instead: Vec<&str> = Vec::new();
    if refused.iter().any(|(_, why)| why == DENIED) {
        instead.push(INSTEAD);
    }
    if refused.iter().any(|(_, why)| why != DENIED) {
        instead.push(
            "A program may not change protected paths (`.git`, `.ader`, `ader.toml`, git hooks and included git \
             config with the links and directories on the way to them, `commondir`, `gitdir`, entries named \
             `HEAD`) or anything outside allow.write. Run it again without touching them; change those by hand.",
        );
    }
    let conflict = |theirs: &[(PathBuf, String)]| Outcome {
        discarded: top,
        conflict: Some(format!(
            "Nothing this program changed was applied. Somebody else worked in the same place while it was \
             running, and their version stays: {}. If you still need the program's changes, look at what is \
             there now and run it again.",
            stage::list(sb, theirs)
        )),
        ..Outcome::default()
    };
    let mut take = None;
    let looked = git.as_ref().map_or(Ok(None), |git| git.take(before, alive)).and_then(|found| {
        take = found;
        // Nothing gets into the repository of a call that is refused anyway.
        take.as_mut().filter(|_| refused.is_empty()).map_or(Ok(()), |take| take.lock(&changes, hidden_dirs))
    });
    match looked {
        Ok(()) => {}
        Err(Halt::Refused(found)) => {
            for refusal in found {
                refused.push((refusal.path, refusal.why));
                if !instead.contains(&refusal.instead) {
                    instead.push(refusal.instead);
                }
            }
        }
        Err(Halt::Theirs(theirs)) if refused.is_empty() => return Ok(conflict(&theirs)),
        Err(Halt::Theirs(_)) => {}
        Err(Halt::Stop(stop)) => return stopped(stop, top),
        Err(Halt::Failed(why)) => return Err(not_applied(&why)),
    }
    if !refused.is_empty() {
        refused.sort();
        refused.dedup();
        return Err(protected_violation(
            format!(
                "the program's changes were NOT applied (nothing was changed in the project): {}",
                stage::list(sb, &refused)
            ),
            &instead.join(" "),
        ));
    }
    // New content and replaced originals go to a directory on the roots' own file system.
    let id = job_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let homes: Vec<Home> = roots
        .iter()
        .map(|root| {
            let (base, dir) = if root.starts_with(sb.root()) || sb.root().starts_with(root) {
                (sb.root().to_owned(), sb.root().join(".ader").join("tmp").join(format!("apply-{id}")))
            } else {
                (root.clone(), root.join(format!(".ader-apply-{id}")))
            };
            Home { root: root.clone(), base, dir }
        })
        .collect();
    let in_git = take.as_ref().map_or(0, git::Take::count);
    let mut last = || take.as_mut().map_or(Ok(()), git::Take::commit);
    let result = stage::apply_and(&changes, &homes, before, alive, &mut last);
    if let (Err(e), Some(broken)) = (&result, take.as_ref().and_then(git::Take::broken)) {
        *touched = true;
        let aside = if e.kept.is_empty() { String::new() } else { format!(". {}", originals(&e.kept)) };
        return Err(HostError::new(format!(
            "exec: applying the program's changes failed ({}), and the repository could not be put back: {broken}{aside}",
            e.message
        )));
    }
    // Also changes that were undone: somebody may have seen them.
    *touched = match &result {
        Ok(applied) => applied.count + in_git > 0,
        Err(e) => e.began,
    };
    let theirs = take.as_ref().map_or(&[][..], git::Take::theirs);
    match result {
        Ok(applied) => Ok(Outcome {
            applied: applied.count + in_git,
            hint: [retained_hint(&applied.retained), take.as_ref().and_then(git::Take::hint)]
                .into_iter()
                .flatten()
                .reduce(|a, b| a + " " + &b),
            refs: take.as_ref().map(git::Take::moved).unwrap_or_default(),
            ..Outcome::default()
        }),
        Err(e) if e.restored && !e.theirs.is_empty() => Ok(conflict(&e.theirs)),
        Err(e) if e.restored && !theirs.is_empty() => Ok(conflict(theirs)),
        Err(e) if e.restored => match e.stopped {
            Some(stop) => stopped(stop, top),
            None => Err(not_applied(&e.message)),
        },
        Err(e) => Err(HostError::new(format!(
            "exec: applying the program's changes failed and could not be undone: {}. {}",
            e.message,
            originals(&e.kept)
        ))),
    }
}

/// Where files are that could not be put back.
fn originals(kept: &[PathBuf]) -> String {
    let kept: Vec<String> = kept.iter().map(|dir| dir.display().to_string()).collect();
    format!("Moved-aside originals are in: {}", kept.join(", "))
}

/// What to tell about leftovers of a commit that went through: the changes are applied, but the
/// directory with the replaced originals could not be removed.
fn retained_hint(retained: &[(PathBuf, String)]) -> Option<String> {
    if retained.is_empty() {
        return None;
    }
    let list: Vec<String> = retained.iter().map(|(dir, why)| format!("{} ({why})", dir.display())).collect();
    Some(format!(
        "the program's changes WERE applied, but ader could not remove what it set aside while applying them: {}. \
         Those directories hold the replaced original files; delete them by hand when you do not need them.",
        list.join(", ")
    ))
}

/// The result of searching write roots for protected paths.
#[derive(Debug, Default)]
pub struct Scan {
    /// Paths that together cover the write roots minus the protected ones.
    pub grants: Vec<PathBuf>,
    /// The directories among them, by device and inode.
    pub dirs: HashMap<(u64, u64), PathBuf>,
    /// Existing protected paths: names, directories that hold a `HEAD`, what git config names.
    pub protected: Vec<PathBuf>,
    /// What is protected on its own account (names, git, the global config file), not only because the
    /// global lookup walks through it. The git paths are all of them, also those outside the roots.
    pub independent: BTreeSet<PathBuf>,
    /// Entries that carry a protected name (not the directories around a `HEAD`).
    /// Everything git configuration names, also outside the roots; a rescan starts from it.
    pub git: GitPaths,
    pub names: BTreeSet<PathBuf>,
    /// Why the search is not complete; then `grants` must not be used.
    pub incomplete: Option<String>,
    /// What was there, unless hard links are checked.
    pub listed: stage::Listed,
}

pub fn protected_name(name: &OsStr) -> bool {
    [".git", ".ader", "ader.toml", "commondir", "gitdir", "HEAD"].iter().any(|p| name.eq_ignore_ascii_case(p))
}

/// How many levels below a write root are searched for protected names, and how long the path of a directory may be. The
/// system takes 4,095 bytes, and something is added to look into the directory. No real project comes near these limits.
/// Without them a program could nest directories until a search has no stack or no open files left.
const MAX_DEPTH: usize = 256;
const MAX_PATH: usize = 4000;

/// Whether the directory `dir` in the write root `root` is beyond what is searched, before a program and after it.
pub fn too_deep(root: &Path, dir: &Path) -> bool {
    dir.components().count() > root.components().count() + MAX_DEPTH || dir.as_os_str().len() > MAX_PATH
}

/// Landlock and mount grants are additive: a writable directory makes everything below it
/// writable, and no rule can carve out `.git` again. So a directory that holds a protected
/// entry is not granted; its other children are, recursively. The result is the minimal list
/// of paths that covers the write roots minus the protected paths. The project root is always
/// split, so a program cannot create `ader.toml` or `.git` there.
///
/// If the search cannot finish (more than `budget` entries, a directory that cannot be listed or
/// is [`too_deep`]) `incomplete` says why and nothing unexamined is granted.
///
/// It continues from `before`, the result of a scan over more roots: what that found (git paths,
/// protected names, protections, a failure to complete) stays found when a root is left out now, and the
/// grants are computed against all of it. A protection is only ever added, never forgotten.
fn scan_after(
    sb: &Sandbox,
    roots: &[PathBuf],
    budget: usize,
    check_links: bool,
    outside: GitPaths,
    before: Option<&Scan>,
) -> Scan {
    let env = |name: &str| env::var_os(name);
    let mut initial = gitconfig::collect_for(sb, &sb.root().join(".ader-scan"), &env);
    initial.extend(outside);
    if let Some(before) = before {
        initial.extend(GitPaths { incomplete: None, ..before.git.clone() });
    }
    // What git says about a write root includes the repositories above it, between the project
    // root and the root itself (their hooks directories, included configs).
    for root in roots {
        initial.extend(gitconfig::collect_for(sb, &root.join(".ader-scan"), &env));
    }
    // A nested repository is only found when the walk reaches its `.git`; what was granted
    // before that (a sibling that its config names as hooks directory) is stale. So the walk is
    // repeated with everything the first one learned. The second finds nothing new: it looks
    // at the same directories.
    let pass = |git: GitPaths| {
        let mut walk = Walk {
            sb,
            root: sb.root(),
            git,
            budget,
            out: Scan::default(),
            links: check_links.then(HashMap::new),
            denied: 0,
            withheld: HashSet::new(),
        };
        for root in roots {
            walk.root = root;
            let covers_project = sb.root().starts_with(root);
            for Part { path, dir } in walk.split(root, covers_project) {
                walk.out.dirs.extend(dir.map(|id| (id, path.clone())));
                walk.out.grants.push(path);
            }
        }
        walk
    };
    let first = pass(initial.clone());
    let Walk { git, mut out, links, withheld, .. } = if first.git != initial {
        let seen = first.out.names;
        let mut second = pass(first.git);
        // What the first walk found stays found, wherever the second one no longer looks.
        second.out.names.extend(seen);
        second
    } else {
        first
    };
    out.incomplete = out.incomplete.take().or_else(|| git.incomplete.clone());
    // A file with links that lie outside what was searched can be changed through them, and
    // Landlock cannot tell. Fail closed.
    for (path, nlink, seen) in links.into_iter().flat_map(HashMap::into_values) {
        if seen < nlink {
            out.incomplete.get_or_insert(format!(
                "`{}` has hard links outside allow.write or inside protected paths, through which a program could change it",
                sb.display(&path)
            ));
        }
    }
    // ader closes what it can neither move nor rename (see `leftovers`). A program could open it again, because Landlock
    // does not forbid that. It cannot open what belongs to somebody else, unless it runs as root.
    let me = rustix::process::geteuid();
    let ours = |uid: u32| me.is_root() || uid == me.as_raw();
    let closed = |path: &&PathBuf| {
        fs::symlink_metadata(path).is_ok_and(|meta| meta.mode() & 0o777 == 0 && ours(meta.uid()))
    };
    if let Some(path) = out.names.iter().find(closed) {
        out.incomplete.get_or_insert(format!(
            "`{}` is closed (mode 000), and a program could open it: check it, and then open or delete it yourself",
            sb.display(path)
        ));
    }
    // A right of Landlock belongs to the directory, not to the place. So it holds wherever the directory is mounted, also
    // for a repository that is mounted below it in only one of those places.
    let mounted = out.dirs.iter().filter(|(id, _)| withheld.contains(id));
    if let Some(path) = mounted.map(|(_, path)| path).min() {
        out.incomplete.get_or_insert(format!(
            "`{}` is mounted in another place as well, and is protected there or holds something that is",
            sb.display(path)
        ));
    }
    let inside = |p: &&PathBuf| p.starts_with(sb.root()) && p.exists();
    out.protected.extend(git.dirs.iter().chain(&git.files).filter(inside).cloned());
    out.protected.extend(out.names.iter().cloned());
    // Where a write root contains the global config directory it stays read-only under bubblewrap.
    out.protected.extend(
        sb.config_dir().filter(|d| roots.iter().any(|r| d.starts_with(r)) && d.is_dir()).map(Path::to_owned),
    );
    out.git = git.clone();
    out.independent = out.protected.iter().chain(&git.dirs).chain(&git.files).cloned().collect();
    if let Some(before) = before {
        out.independent.extend(before.independent.iter().cloned());
    }
    if let Some(before) = before {
        out.names.extend(before.names.iter().cloned());
        out.protected.extend(before.protected.iter().cloned());
        if out.incomplete.is_none() {
            out.incomplete = before.incomplete.clone();
        }
    }
    // So do the real directories the lookup of the global file walks through (also those it only
    // enters to leave again through `..`). Not a write root itself: that would end all writing in it.
    out.protected.extend(
        sb.lookup_dirs().filter(|d| roots.iter().any(|r| d.starts_with(r) && d != r)).map(Path::to_owned),
    );
    out.protected.sort();
    out.protected.dedup();
    out.grants.sort();
    out.grants.dedup();
    out
}

/// Path, link count and links seen of one file identity.
type LinkCount = (PathBuf, u64, u64);

struct Walk<'a> {
    sb: &'a Sandbox,
    /// The write root that is searched.
    root: &'a Path,
    git: GitPaths,
    budget: usize,
    out: Scan,
    /// (path, link count, links seen) per file identity, when links are checked.
    links: Option<HashMap<(u64, u64), LinkCount>>,
    /// Above zero while inside a directory that holds a `HEAD`: nothing there is granted, so a
    /// name there does not satisfy the link count of a file that is.
    denied: usize,
    /// Device and inode of the directories that are not granted as a whole.
    withheld: HashSet<(u64, u64)>,
}

/// Something to grant. A directory comes with its device and inode.
struct Part {
    path: PathBuf,
    dir: Option<(u64, u64)>,
}

impl Walk<'_> {
    fn incomplete(&mut self, why: String) -> Vec<Part> {
        self.out.incomplete.get_or_insert(why);
        Vec::new()
    }

    /// Counts one name of a file that has several, for the check that all of them are inside the roots.
    fn count_link(&mut self, path: &Path, meta: &fs::Metadata) {
        if self.denied > 0 {
            return;
        }
        if let (Some(links), true) = (&mut self.links, meta.nlink() > 1) {
            let seen = links.entry((meta.dev(), meta.ino())).or_insert((path.to_owned(), meta.nlink(), 0));
            seen.2 += 1;
        }
    }

    /// What to grant for `dir`: only `dir` when nothing in it is protected.
    fn split(&mut self, dir: &Path, must_split: bool) -> Vec<Part> {
        if too_deep(self.root, dir) {
            let dir = stage::short(self.sb, dir);
            return self.incomplete(format!("a directory is nested too deep to be searched: `{dir}`"));
        }
        let meta = match fs::symlink_metadata(dir) {
            Ok(meta) => meta,
            // A write root that does not exist grants nothing.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
            Err(e) => return self.incomplete(format!("cannot examine {}: {e}", dir.display())),
        };
        // A write root that is itself a protected path (an empty hooks directory that another
        // root's repository names) is not granted. Below a root this is checked per entry.
        if self.denied == 0 && self.git.hold(dir) {
            // Not granted, but searched for planted protected names like any protected path.
            self.denied += 1;
            let _ = self.split(dir, false);
            self.denied -= 1;
            return Vec::new();
        }
        if !meta.is_dir() {
            if protected_name(dir.file_name().unwrap_or_default()) {
                self.out.names.insert(dir.to_owned());
            }
            if protected_name(dir.file_name().unwrap_or_default()) || meta.file_type().is_symlink() {
                return Vec::new();
            }
            // A file granted by itself can have other names outside the write roots too.
            if meta.is_file() {
                self.count_link(dir, &meta);
            }
            return vec![Part { path: dir.to_owned(), dir: None }];
        }
        let id = (meta.dev(), meta.ino());
        // One more than allowed, to see that there are more.
        let all = fs::read_dir(dir)
            .and_then(|e| e.take(self.budget.saturating_add(1)).collect::<Result<Vec<_>, _>>());
        let entries = match all {
            Ok(entries) => entries,
            Err(e) => return self.incomplete(format!("cannot list {}: {e}", dir.display())),
        };
        if entries.len() > self.budget {
            self.budget = 0;
            return self
                .incomplete(format!("more than the limit of directory entries under {}", dir.display()));
        }
        self.budget -= entries.len();
        if self.links.is_none() {
            self.out.listed.add(dir, &meta, &entries);
        }
        if entries.iter().any(|e| e.file_name().eq_ignore_ascii_case(".git")) {
            self.git.extend(gitconfig::repository(self.sb, dir));
        }
        // A directory with an entry named HEAD is treated like `.git`: nothing at or below it.
        if entries.iter().any(|e| e.file_name().eq_ignore_ascii_case("HEAD")) {
            self.out.protected.push(dir.to_owned());
            // Nothing here is granted, but the other protected names in it still count.
            for entry in &entries {
                if protected_name(&entry.file_name()) {
                    self.out.names.insert(entry.path());
                } else if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    self.denied += 1;
                    let _ = self.split(&entry.path(), false);
                    self.denied -= 1;
                }
            }
            return Vec::new();
        }
        // Below a protected name nothing is given, so nobody asks for the parts.
        let given = self.denied == 0;
        let mut whole = given && !must_split;
        let mut parts = Vec::new();
        for entry in entries {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                // What cannot be classified cannot be granted, and might hide a protected entry.
                whole = false;
                self.incomplete(format!("cannot examine {}", path.display()));
                continue;
            };
            if protected_name(&entry.file_name()) {
                self.out.names.insert(path);
                whole = false;
            } else if self.sb.in_config(&path) {
                // The global config (its directory, or a link on the way to it): never granted, and
                // not entered, so that nothing in it counts as a name of a hard-linked file.
                whole = false;
            } else if self.git.hold(&path) {
                whole = false;
                // Not granted, but a program may plant a protected name in there too: the names
                // are recorded (nothing of it is granted or counted).
                if kind.is_dir() {
                    self.denied += 1;
                    let _ = self.split(&path, false);
                    self.denied -= 1;
                }
            } else if kind.is_dir() {
                let sub = self.split(&path, false);
                if sub.len() == 1 && sub[0].path == path {
                    parts.extend(sub);
                } else {
                    whole = false;
                    parts.extend(sub);
                }
            } else if kind.is_file() {
                // Without the metadata the link count is unknown: not "no links" but "cannot tell".
                if self.links.is_some() {
                    match entry.metadata() {
                        Ok(meta) => self.count_link(&path, &meta),
                        Err(e) => {
                            self.incomplete(format!("cannot examine {}: {e}", path.display()));
                        }
                    }
                }
                if given {
                    parts.push(Part { path, dir: None });
                }
            }
            // A symlink is not granted: what it points to is decided by its own target's rules.
        }
        // A grant of the directory would let a program remove or replace what the config needs below it.
        if self.git.any_below(dir) || self.sb.holds_config(dir) {
            whole = false;
        }
        if whole {
            vec![Part { path: dir.to_owned(), dir: Some(id) }]
        } else {
            self.withheld.insert(id);
            parts
        }
    }
}

/// Whether a program that exited with `code` and wrote `stderr` did not run at all because the
/// sandbox could not be set up (or could not clean up after it).
pub fn setup_failure(code: Option<i32>, stderr: &[u8]) -> Option<String> {
    let marker = ader_sandbox::SETUP_FAILED.as_bytes();
    if code != Some(i32::from(ader_sandbox::SETUP_EXIT)) || !stderr.starts_with(marker) {
        return None;
    }
    let text = String::from_utf8_lossy(stderr);
    Some(
        text.lines()
            .next()
            .unwrap_or_default()
            .trim_start_matches(ader_sandbox::SETUP_FAILED)
            .trim()
            .to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ader_config::Allow;

    fn allow(write: &[&str]) -> Allow {
        Allow {
            read: vec![".".into()],
            write: write.iter().map(|s| (*s).to_owned()).collect(),
            exec: vec![],
            net: vec![],
            env_files: false,
        }
    }

    fn scan(sb: &Sandbox, roots: &[PathBuf], budget: usize, check_links: bool) -> Scan {
        scan_after(sb, roots, budget, check_links, GitPaths::default(), None)
    }

    #[test]
    fn a_command_timeout_before_the_commit_is_a_result_and_the_other_stops_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (upper, job) = (root.join("upper"), root.join("call-1-0-0"));
        fs::create_dir_all(&upper).unwrap();
        fs::create_dir_all(&job).unwrap();
        fs::write(upper.join("new"), "x").unwrap();
        let sb = Sandbox::new(&root, &allow(&["."])).unwrap();
        let overlays = vec![(root.clone(), upper)];
        let mut applied = false;
        let before = stage::Before::now(&root, &job, &[], stage::Listed::default()).unwrap();
        let plan = Staged {
            hidden: BTreeSet::new(),
            hidden_dirs: BTreeSet::new(),
            covered: Vec::new(),
            overlays,
            protected: BTreeSet::new(),
            crossed: BTreeSet::new(),
            before,
            git: None,
        };
        let mut finish = |stop| finish_staged(&sb, &plan, &job, true, &|| Err(stop), &mut applied);
        let outcome = finish(Stop::CommandTimeout).unwrap();
        assert!(outcome.timed_out && outcome.applied == 0, "{outcome:?}");
        for stop in [Stop::Cancelled, Stop::ScriptDeadline] {
            let e = finish(stop).unwrap_err();
            assert!(e.message.contains("NOT applied"), "{e:?}");
        }
        assert!(!applied && !root.join("new").exists());
    }

    #[test]
    fn the_shared_fallback_for_the_staging_root_is_private_to_the_user() {
        let dir = tempfile::tempdir().unwrap();
        let root = default_stage_root(dir.path());
        if root.starts_with(env::temp_dir()) {
            let name = root.file_name().unwrap().to_string_lossy().into_owned();
            assert_eq!(name, format!("ader-stage-{}", rustix::process::geteuid().as_raw()));
        }
    }

    thread_local! {
        pub(super) static FAIL_SETUP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    #[test]
    fn a_setter_drops_the_cached_readiness_only_when_the_probe_input_changes() {
        let runtime = || {
            SandboxRuntime::new(
                SandboxBackend::Auto,
                PathBuf::from("/nonexistent-project"),
                PathBuf::from("/nonexistent-helper"),
                Some(PathBuf::from("/nonexistent-bwrap")),
                Vec::new(),
            )
        };
        let probed = |r: &SandboxRuntime| (r.landlock.get().is_some(), r.bwrap.get().is_some());
        let mut r = runtime();
        let _ = (r.landlock_ready(), r.bwrap_ready());
        assert_eq!(probed(&r), (true, true));

        // The same value: the results stay.
        r.set_helper(PathBuf::from("/nonexistent-helper"));
        r.set_bwrap(PathBuf::from("/nonexistent-bwrap"));
        let same_root = r.stage_root.clone();
        r.set_stage_root(same_root);
        assert_eq!(probed(&r), (true, true));

        // Another bubblewrap or staging root: only its result goes.
        r.set_bwrap(PathBuf::from("/nonexistent-other-bwrap"));
        assert_eq!(probed(&r), (true, false));
        let _ = r.bwrap_ready();
        r.set_stage_root(PathBuf::from("/nonexistent-stage"));
        assert_eq!(probed(&r), (true, false));

        // Another helper: both go.
        let _ = r.bwrap_ready();
        r.set_helper(PathBuf::from("/nonexistent-other-helper"));
        assert_eq!(probed(&r), (false, false));
    }

    #[test]
    fn two_runtimes_of_a_process_never_choose_the_same_call_directory() {
        let stage = tempfile::tempdir().unwrap();
        // The number in `call-<pid>-<number>-<nanos>`: the clock alone does not keep two names apart.
        let number = || {
            let project = stage.path().to_path_buf();
            let helper = PathBuf::from("/nonexistent-helper");
            let mut runtime =
                SandboxRuntime::new(SandboxBackend::Landlock, project, helper, None, Vec::new());
            runtime.set_stage_root(stage.path().join("stage"));
            let (dir, _lock) = runtime.call_dir().unwrap();
            let name = dir.file_name().unwrap().to_str().unwrap().to_owned();
            name.split('-').nth(2).unwrap().to_owned()
        };
        assert_ne!(number(), number());
    }

    #[test]
    fn a_failed_job_setup_leaves_no_directory_behind() {
        let stage = tempfile::tempdir().unwrap();
        let runtime = SandboxRuntime::new(
            SandboxBackend::Landlock,
            stage.path().to_path_buf(),
            PathBuf::from("/nonexistent-helper"),
            None,
            Vec::new(),
        );
        let mut runtime = runtime;
        runtime.set_stage_root(stage.path().join("stage"));
        FAIL_SETUP.with(|f| f.set(true));
        let failed = runtime.call_dir();
        FAIL_SETUP.with(|f| f.set(false));
        assert!(failed.is_err());
        assert_eq!(
            fs::read_dir(stage.path().join("stage")).unwrap().count(),
            0,
            "a new-<id> directory was left"
        );
        // And the next call works.
        assert!(runtime.call_dir().is_ok());
    }

    #[test]
    fn only_generated_job_names_are_job_directories() {
        let job = |n: &str| is_job_name(OsStr::new(n));
        assert!(job("call-123-0-456") && job("call-1-17-0"));
        assert!(!job("call-notes") && !job("call-1-2") && !job("call-1-2-3-4") && !job("call--1-2"));
        assert!(!job("call-1-x-3") && !job("xcall-1-2-3") && !job("call-1-2-3 "));
    }

    #[test]
    fn the_project_root_is_split_around_protected_entries() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for d in [".git", ".ader", "src/deep", "target"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        fs::write(root.join("ader.toml"), "").unwrap();
        fs::write(root.join("README.md"), "").unwrap();
        let sb = Sandbox::new(&root, &allow(&["."])).unwrap();
        let found = scan(&sb, sb.write_roots(), 1000, false);
        assert_eq!(found.grants, [root.join("README.md"), root.join("src"), root.join("target")]);
        assert!(found.incomplete.is_none());
    }

    #[test]
    fn a_write_root_that_the_settings_protect_is_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for d in [".git", "tools/hooks/more", "tools/free"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        fs::write(root.join(".git/config"), "[core]\nhooksPath = tools/hooks\n").unwrap();
        let sb = Sandbox::new(&root, &allow(&["tools/hooks", "tools/hooks/more", "tools/free"])).unwrap();
        assert_eq!(write_roots(&sb), [root.join("tools/free")]);
    }

    #[test]
    fn a_nested_repository_and_a_head_file_are_kept_out_at_any_depth() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for d in ["vendor/lib/.git", "vendor/other", "bare", "deep/a/b/c/d/e/f/.git"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        fs::write(root.join("vendor/lib/a.c"), "").unwrap();
        fs::write(root.join("bare/HEAD"), "").unwrap();
        fs::write(root.join("deep/a/b/c/d/e/f/x"), "").unwrap();
        let sb = Sandbox::new(&root, &allow(&["vendor", "bare", "deep"])).unwrap();
        let found = scan(&sb, sb.write_roots(), 1000, false);
        assert_eq!(
            found.grants,
            [root.join("deep/a/b/c/d/e/f/x"), root.join("vendor/lib/a.c"), root.join("vendor/other")]
        );
    }

    #[test]
    fn a_directory_beyond_the_limits_of_the_search_makes_it_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let sb = Sandbox::new(&root, &allow(&["."])).unwrap();
        let search = |sb: &Sandbox| scan(sb, sb.write_roots(), 1000, false);
        let mut deepest = root.clone();
        deepest.extend(std::iter::repeat_n("d", MAX_DEPTH));
        fs::create_dir_all(&deepest).unwrap();
        assert_eq!((search(&sb).incomplete, search(&sb).grants), (None, vec![root.join("d")]));
        fs::create_dir(deepest.join("d")).unwrap();
        let why = search(&sb).incomplete.unwrap();
        assert!(why.starts_with("a directory is nested too deep to be searched: `d/d/d/"), "{why}");
        assert!(why.len() < 350, "{why}");
        // The levels count from the write root.
        assert_eq!(search(&Sandbox::new(&root, &allow(&["d/d"])).unwrap()).incomplete, None);
        fs::remove_dir_all(root.join("d")).unwrap();

        let mut longest = root.clone();
        while longest.as_os_str().len() <= MAX_PATH {
            longest.push("n".repeat(50));
        }
        fs::create_dir_all(&longest).unwrap();
        assert!(search(&sb).incomplete.unwrap().contains("nested too deep"));
        fs::remove_dir(&longest).unwrap();
        assert_eq!(search(&sb).incomplete, None);
    }

    /// ader closes what it can neither move nor rename. A later program could open that again.
    #[test]
    fn a_closed_protected_name_makes_the_search_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("a/b/.git")).unwrap();
        fs::create_dir_all(root.join("c")).unwrap();
        fs::write(root.join("c/HEAD"), "").unwrap();
        std::os::unix::fs::symlink("nowhere", root.join("a/HEAD")).unwrap();
        let sb = Sandbox::new(&root, &allow(&["."])).unwrap();
        let why = || scan(&sb, sb.write_roots(), 1000, false).incomplete;
        assert_eq!(why(), None);
        for name in ["a/b/.git", "c/HEAD"] {
            let set = |mode| fs::set_permissions(root.join(name), fs::Permissions::from_mode(mode)).unwrap();
            set(0);
            let closed = why().unwrap();
            set(0o700);
            assert!(closed.contains(name) && closed.contains(" is closed "), "{closed}");
            assert_eq!(why(), None, "{name}");
        }
    }

    /// Everything in `dir`, without following links.
    fn everything(dir: &Path, all: &mut Vec<(PathBuf, u32)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            all.push((entry.path(), entry.metadata().unwrap().mode()));
            if entry.file_type().unwrap().is_dir() {
                everything(&entry.path(), all);
            }
        }
        all.sort();
    }

    /// The search after a program has to agree with the one before it, or it takes what is not the program's.
    #[test]
    fn only_what_is_new_where_the_program_could_write_is_taken_away() {
        const NAMES: [&str; 12] =
            ["a", "b", "c", "d", "cfg", ".git", ".GIT", "HEAD", ".ader", "ader.toml", "commondir", "gitdir"];
        let (mut planted_somewhere, mut left_somewhere) = (0, 0);
        for seed in 1..=150_u64 {
            let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let mut below = |n: usize| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state % n as u64) as usize
            };
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            // As before every program. With a file there, nothing can be moved away, only renamed.
            let shelf = seed % 3 != 0;
            match shelf {
                true => fs::create_dir(root.join(".ader")).unwrap(),
                false => fs::write(root.join(".ader"), "").unwrap(),
            }
            let mut dirs = vec![root.clone(), root.join("a"), root.join("b")];
            dirs.iter().skip(1).for_each(|d| fs::create_dir(d).unwrap());
            for _ in 0..40 {
                let path = dirs[below(dirs.len())].join(NAMES[below(NAMES.len())]);
                // It may be there already.
                match below(10) {
                    0..=5 if fs::create_dir(&path).is_ok() => dirs.push(path),
                    6 => drop(std::os::unix::fs::symlink(&dirs[below(dirs.len())], &path)),
                    _ => drop(fs::OpenOptions::new().write(true).create_new(true).open(&path)),
                }
            }
            // One of the directories holds the user's settings, one is named as a place for hooks.
            let hooks = dirs[below(dirs.len())].clone();
            let settings = format!("[core]\n\thooksPath = {}\n", hooks.display());
            let _ = fs::create_dir(root.join(".git"));
            let _ = fs::write(root.join(".git/config"), settings);
            let config = dirs[below(dirs.len())].join("ader.toml");
            let write = [&["."] as &[&str], &["a", "b"], &["a", "."]][below(3)];
            let mut sb = Sandbox::new(&root, &allow(write)).unwrap();
            if config != root.join("ader.toml") && config.is_file() {
                sb.protect_global_config(&config).unwrap();
            }
            let mut roots = write_roots(&sb);
            let found = settled_scan(&sb, &mut roots, 10_000, true, GitPaths::default());
            assert_eq!(found.incomplete, None, "{seed}");
            let mut before = Vec::new();
            everything(&root, &mut before);
            let unchanged = |what: &str, planted: &Planted| {
                let mut after = Vec::new();
                everything(&root, &mut after);
                assert_eq!(before, after, "{seed}, {what}: {planted:?}");
            };
            let can_write = |d: &Path| found.grants.iter().any(|g| d.starts_with(g));
            let (writable, other): (Vec<_>, Vec<_>) = dirs.iter().partition(|d| can_write(d));
            let given = Native { roots, dirs: found.dirs.into_keys().collect() };
            // What was there before stays, although nobody wrote down what that was.
            let clean = || remove_planted(&sb, &given, &root.join("nothing"));
            let planted = clean();
            assert_eq!((planted.count, &planted.incomplete), (0, &None), "{seed}: {planted:?}");
            unchanged("nothing new", &planted);

            // What a program can create, and what only somebody else can.
            let mut new = [BTreeSet::new(), BTreeSet::new()];
            let mut inside = 0;
            for (i, (dirs, new)) in [writable, other].into_iter().zip(&mut new).enumerate() {
                for _ in 0..if dirs.is_empty() { 0 } else { 5 } {
                    let path = dirs[below(dirs.len())].join([".git", "HEAD", "ader.toml"][below(3)]);
                    if fs::symlink_metadata(&path).is_err() && new.insert(path.clone()) {
                        if below(2) == 0 {
                            fs::create_dir_all(path.join("sub/HEAD")).unwrap();
                            inside += usize::from(i == 0);
                        } else {
                            fs::write(&path, "x").unwrap();
                        }
                    }
                }
            }
            let [new, theirs] = new;
            planted_somewhere += new.len();
            left_somewhere += theirs.len();
            let planted = clean();
            // What keeps its place is searched, too.
            let count = new.len() + if shelf { 0 } else { inside };
            assert_eq!((planted.count, &planted.incomplete), (count, &None), "{seed}: {planted:?}");
            assert!(new.iter().all(|path| fs::symlink_metadata(path).is_err()), "{seed}: {planted:?}");
            assert_eq!(planted.list.is_some(), shelf && count > 0, "{seed}: {planted:?}");
            if !shelf {
                assert_eq!(clean().count, 0, "{seed}: what is left hinders nobody");
                let mut left = Vec::new();
                everything(&root, &mut left);
                let renamed =
                    |path: &Path| path.file_name().unwrap().to_str().unwrap().starts_with("ader-removed-");
                left.retain(|(path, _)| renamed(path));
                assert_eq!(left.len(), count, "{seed}: {left:?}");
                // The inner ones go with the outer ones.
                left.iter()
                    .for_each(|(path, _)| drop(fs::remove_file(path).or_else(|_| fs::remove_dir_all(path))));
            }
            if let Some(list) = &planted.list {
                let list = fs::read_to_string(list).unwrap();
                assert_eq!(
                    list.lines().filter(|line| line.contains('\t')).count(),
                    new.len(),
                    "{seed}: {list}"
                );
                remove_tree(&root.join(".ader/removed")).unwrap();
            }
            for path in theirs {
                assert!(path.exists(), "{seed}, {}: {planted:?}", path.display());
                let _ = fs::remove_file(&path).or_else(|_| fs::remove_dir_all(&path));
            }
            unchanged("something new", &planted);
        }
        assert!(planted_somewhere > 100 && left_somewhere > 100, "{planted_somewhere}, {left_somewhere}");
    }

    #[test]
    fn the_user_and_the_script_hear_of_what_was_planted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let sb = Sandbox::new(&root, &allow(&["."])).unwrap();
        let names = |dir: &str, how: &str| -> Vec<_> {
            (0..10).map(|i| (root.join(format!("{dir}/{i}/.git")), how.to_owned())).collect()
        };
        let say = |planted: Planted| {
            let (notice, error) = report(&sb, planted).unwrap();
            assert!(error.message.len() < 1500 && notice.len() < 1500, "{notice}\n{}", error.message);
            (notice, error.message)
        };
        assert!(report(&sb, Planted::default()).is_none());

        // What is still there comes first.
        let (kept, removed) = (names("a", "could NOT be removed: busy"), names("b", "moved away"));
        let list = Some(root.join(".ader/removed/now.txt"));
        let doubts = vec!["It is open.".to_owned()];
        let planted = Planted { kept, removed, count: 25, list, in_place: false, doubts, incomplete: None };
        let (notice, error) = say(planted);
        assert!(notice.ends_with(" It is open.") && !error.contains("open"), "{notice}");
        for text in [&notice, &error] {
            assert!(text.contains(": `a/0/.git` (could NOT be removed: busy), "), "{text}");
            assert!(text.contains("`a/9/.git` (could NOT be removed: busy), and 15 more"), "{text}");
        }
        assert!(notice.contains("`.ader/removed/now.txt` says where to find what was moved"), "{notice}");
        assert!(!notice.contains("rename it back"), "{notice}");
        let (notice, _) = say(Planted { kept: names("a", "busy"), count: 10, ..Planted::default() });
        assert!(!notice.contains("yours") && !notice.contains(".txt"), "{notice}");

        let incomplete = Some("cannot search /root".to_owned());
        let (notice, error) = say(Planted { incomplete: incomplete.clone(), ..Planted::default() });
        assert!(notice.starts_with("ader cannot search the whole project"), "{notice}");
        assert!(
            notice.contains("(cannot search /root)") && error.contains("(cannot search /root)"),
            "{error}"
        );
        let removed = names("b", "renamed to `ader-removed-git-1`");
        let planted = |list, incomplete| {
            let removed = removed.clone();
            Planted { removed, count: 10, list, in_place: true, incomplete, ..Planted::default() }
        };
        let (notice, error) = say(planted(None, incomplete));
        for text in [&notice, &error] {
            assert!(text.contains("`b/9/.git` (renamed to `ader-removed-git-1`)"), "{text}");
            assert!(text.contains("cannot search /root"), "{text}");
        }
        assert!(
            !notice.contains(".txt") && notice.contains(" If one of them is yours, check it"),
            "{notice}"
        );
        // Some could be moved, and then the disk was full.
        let (notice, _) = say(planted(Some(root.join(".ader/removed/now.txt")), None));
        assert!(
            notice.contains("now.txt`") && notice.contains(" If one of the others is yours, check it"),
            "{notice}"
        );
    }

    /// A call whose program can write in `dir`.
    fn native(root: &Path, dir: &fs::Metadata) -> Job {
        let job_dir = root.join("job");
        fs::create_dir(&job_dir).unwrap();
        Job {
            lock: File::create(job_dir.join("lock")).unwrap(),
            dir: job_dir,
            command: None,
            plan: Plan::Native(Native {
                roots: vec![root.to_owned()],
                dirs: [(dir.dev(), dir.ino())].into(),
            }),
            handoff: None,
            running: false,
            applied: false,
            sb: Sandbox::new(root, &allow(&["."])).unwrap(),
            commits: Commits::Off,
            hidden: BTreeSet::new(),
            cwd: root.to_owned(),
            notices: Arc::default(),
        }
    }

    /// It goes at the end of the call at the latest.
    #[test]
    fn what_the_program_keeps_for_itself_goes_first_if_a_name_cannot_be_moved() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir(root.join("src")).unwrap();
        let mut job = native(&root, &fs::metadata(root.join("src")).unwrap());
        let mut clean = |shelf: bool| {
            fs::create_dir_all(root.join("src/.git")).unwrap();
            fs::create_dir_all(job.scratch().join("cache")).unwrap();
            if shelf {
                fs::create_dir(root.join(".ader")).unwrap();
            }
            assert!(job.finish(true, Some(0), b"", &|| Ok(())).is_err());
            assert!(!root.join("src/.git").exists());
            job.scratch().exists()
        };
        assert_eq!([false, true].map(&mut clean), [false, true]);
    }

    /// Until then whatever is new is somebody else's.
    #[test]
    fn nothing_is_cleaned_up_after_a_program_that_was_never_started() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src/.git")).unwrap();
        let src = fs::metadata(root.join("src")).unwrap();
        for started in [false, true] {
            let mut job = native(&root, &src);
            let notices = job.notices.clone();
            if started {
                job.command();
            }
            drop(job);
            assert_eq!(root.join("src/.git").exists(), !started);
            assert_eq!(notices.lock().unwrap().len(), usize::from(started));
            assert!(!root.join("job").exists());
        }
    }

    #[test]
    fn an_exhausted_budget_grants_nothing_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for i in 0..20 {
            fs::create_dir_all(root.join(format!("d{i}/sub"))).unwrap();
        }
        let sb = Sandbox::new(&root, &allow(&["."])).unwrap();
        // Every entry counts once, also a directory.
        assert_eq!(scan(&sb, sb.write_roots(), 40, false).incomplete, None);
        for budget in [39, 10, 0] {
            let found = scan(&sb, sb.write_roots(), budget, false);
            assert!(found.incomplete.is_some_and(|w| w.contains("limit")), "{budget}");
        }
    }

    #[test]
    fn the_global_config_directory_is_never_granted_for_writing() {
        for file_present in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            fs::create_dir_all(root.join("cfg/ader")).unwrap();
            fs::create_dir_all(root.join("cfg/other")).unwrap();
            fs::write(root.join("README.md"), "").unwrap();
            fs::write(root.join("cfg/sibling.txt"), "").unwrap();
            fs::write(root.join("cfg/ader/companion.toml"), "").unwrap();
            if file_present {
                fs::write(root.join("cfg/ader/ader.toml"), "").unwrap();
            }
            let mut sb = Sandbox::new(&root, &allow(&["."])).unwrap();
            sb.protect_global_config(&root.join("cfg/ader/ader.toml")).unwrap();
            let found = scan(&sb, &write_roots(&sb), 1000, true);
            assert_eq!(
                found.grants,
                [root.join("README.md"), root.join("cfg/other"), root.join("cfg/sibling.txt")],
                "file present: {file_present}"
            );
        }
    }

    #[test]
    fn what_the_first_scan_found_stays_found_when_a_nested_root_is_dropped() {
        for hooks in ["area/transit", "area/vendor/hooks"] {
            for check_links in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                let root = dir.path().canonicalize().unwrap();
                for d in ["area/transit/out/inner/.git", "area/store", "area/vendor/.git"] {
                    fs::create_dir_all(root.join(d)).unwrap();
                }
                let config = "[core]\n\thooksPath = ../../../way/../hooks\n";
                fs::write(root.join("area/transit/out/inner/.git/config"), config).unwrap();
                fs::write(root.join("area/store/ader.toml"), "[budget]\n").unwrap();
                fs::write(root.join("area/vendor/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
                fs::write(
                    root.join("area/vendor/.git/config"),
                    format!("[core]\n\thooksPath = {}\n", root.join(hooks).display()),
                )
                .unwrap();
                std::os::unix::fs::symlink("transit/../store", root.join("area/cfg")).unwrap();
                let mut sb = Sandbox::new(&root, &allow(&["area", "area/transit/out"])).unwrap();
                sb.protect_global_config(&root.join("area/cfg/ader.toml")).unwrap();
                let mut roots = write_roots(&sb);
                assert!(roots.contains(&root.join("area/transit/out")), "{roots:?}");
                let found = settled_scan(&sb, &mut roots, 1000, check_links, GitPaths::default());
                // The nested root is dropped when the hooks directory is at or above it; the rest stays.
                let dropped = !roots.contains(&root.join("area/transit/out"));
                assert_eq!(dropped, hooks == "area/transit", "{hooks} {check_links}: {roots:?}");
                let inner = root.join("area/transit/out/inner/.git");
                assert!(found.names.contains(&inner), "{hooks} {check_links}: {:?}", found.names);
                assert!(found.protected.contains(&inner), "{hooks} {check_links}");
                assert!(found.independent.contains(&inner), "{hooks} {check_links}");
                assert!(found.git.dirs.contains(&root.join(hooks)), "{hooks} {check_links}: {:?}", found.git);
                assert!(found.git.crossed.contains(&root.join("area/way")), "{hooks} {check_links}");
                assert!(found.incomplete.is_none(), "{:?}", found.incomplete);
            }
        }
    }

    #[test]
    fn a_global_config_directory_that_does_not_exist_yet_is_not_granted_either() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("cfg/other")).unwrap();
        let mut sb = Sandbox::new(&root, &allow(&["."])).unwrap();
        sb.protect_global_config(&root.join("cfg/ader/ader.toml")).unwrap();
        let found = scan(&sb, &write_roots(&sb), 1000, true);
        assert_eq!(found.grants, [root.join("cfg/other")]);
    }

    #[test]
    fn a_write_root_above_the_global_config_keeps_its_other_entries() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for d in ["settings/ader", "settings/other"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        let mut sb = Sandbox::new(&root, &allow(&["settings"])).unwrap();
        sb.protect_global_config(&root.join("settings/ader/ader.toml")).unwrap();
        let roots = write_roots(&sb);
        assert_eq!(roots, [root.join("settings")]);
        let found = scan(&sb, &roots, 1000, true);
        assert_eq!(found.grants, [root.join("settings/other")]);
    }

    #[test]
    fn a_directory_walked_to_reach_a_dotdot_in_the_config_link_is_not_granted_whole() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for d in ["realdir/sub", "store", "other"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        fs::write(root.join("store/ader.toml"), "").unwrap();
        std::os::unix::fs::symlink("realdir/sub/../../store", root.join("cfg")).unwrap();
        let mut sb = Sandbox::new(&root, &allow(&["."])).unwrap();
        sb.protect_global_config(&root.join("cfg/ader.toml")).unwrap();
        let found = scan(&sb, &write_roots(&sb), 1000, true);
        assert_eq!(found.grants, [root.join("other")]);
    }

    #[test]
    fn a_directory_that_a_repository_leads_through_is_granted_by_itself() {
        // The repository is found after `a/b` was looked at, or it lies above.
        for (repo, hooks, roots) in [
            ("z/sub", "../../a/b/step/../../../../hooks", &["a/b", "z"][..]),
            ("a", "b/step/../../../../hooks", &["a/b"]),
        ] {
            let outer = tempfile::tempdir().unwrap();
            let outer = outer.path().canonicalize().unwrap();
            let root = outer.join("project");
            for d in ["project/a/b/step", "project/a/b/other", "project/z/sub", "git"] {
                fs::create_dir_all(outer.join(d)).unwrap();
            }
            // Its settings and its hooks lie outside, so the way there is all that is found.
            fs::write(root.join(repo).join(".git"), format!("gitdir: {}", outer.join("git").display()))
                .unwrap();
            fs::write(outer.join("git/config"), format!("[core]\nhooksPath = {hooks}")).unwrap();
            let sb = Sandbox::new(&root, &allow(roots)).unwrap();
            let roots: Vec<PathBuf> = roots.iter().map(|r| root.join(r)).collect();
            let found = scan(&sb, &roots, 1000, true);
            assert_eq!(found.grants, [root.join("a/b/other"), root.join("a/b/step")], "{repo}");
        }
    }

    #[test]
    fn only_the_helper_failure_marker_with_its_exit_code_is_a_setup_failure() {
        let marker = format!("{} cannot enter the cgroup\nmore", ader_sandbox::SETUP_FAILED);
        let exit = Some(i32::from(ader_sandbox::SETUP_EXIT));
        assert_eq!(setup_failure(exit, marker.as_bytes()).as_deref(), Some("cannot enter the cgroup"));
        assert_eq!(setup_failure(Some(1), marker.as_bytes()), None);
        assert_eq!(setup_failure(exit, b"a program wrote this"), None);
    }
}
