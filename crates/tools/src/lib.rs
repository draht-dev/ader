//! Host functions the model's scripts can call: `fs.read`, `fs.write`, `fs.remove`,
//! `fs.rename`, `fs.list`, `exec` and, with hosts in `allow.net`, `net.fetch`, each behind the
//! [`ader_hooks::Pipeline`].
//!
//! A function returns complete data or a typed error; partial data only when the script asked
//! for a part, and then marked in a field. Programs started by `exec` run in an OS sandbox
//! (see the `ader-sandbox` crate) unless `[sandbox] backend = "off"`.

mod args;
#[cfg(test)]
mod budget_tests;
mod bwrap_advice;
mod catalog;
mod code;
mod deny;
mod discovery;
mod exec;
mod fs;
mod git;
mod gitconfig;
mod gitindex;
mod late;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod leftovers;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
#[path = "leftovers_unsupported.rs"]
mod leftovers;
mod lock;
mod names;
mod net;
mod net_fetch;
mod net_lookup;
mod net_proxy;
mod offline;
mod outer_repository;
mod ownership;
mod paths;
mod prefix;
mod ranking;
mod refusal;
mod render;
mod sandbox;
mod schema;
mod seen;
mod service;
mod stage;
mod toolchain;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Instant;

use ader_config::{Config, McpTransport};
use ader_engine::{CallContext, Host, HostError};
pub use ader_hooks::TruncateField;
use ader_hooks::{BudgetUse, Call, HostCall, Pipeline, Prepared, Redactor, TaskBudgets, TaskSpills, Until};
use serde_json::Value;

use crate::args::Spec;
use crate::bwrap_advice::BwrapAdvice;
use crate::deny::Deny;
use crate::discovery::fit_answer;
use crate::exec::{ExecEnv, Program};
use crate::fs::FileLimit;
use crate::late::Late;
use crate::net::{Net, Record};
use crate::net_fetch::Keep;
use crate::paths::Sandbox;
use crate::sandbox::SandboxRuntime;
use crate::toolchain::Toolchains;

pub use crate::lock::{ExclusiveGuard, LockError, ProjectLock, SharedGuard};

pub use catalog::{
    CatalogBuilder, CatalogError, Names, Namespace, NamespaceInfo, SanitizedCatalog, Signature, Source,
    ToolCatalog, ToolEntry, MAX_CATALOG_TEXT_BYTES, MAX_DESCRIPTION_BYTES, MAX_INSTRUCTIONS_BYTES,
    MAX_NAMESPACE_DEPTH, MAX_SCHEMA_DEPTH, OWN_NAMESPACES,
};
pub use code::worker::{
    dispatch as code_parse_dispatch, dispatch_faulty as code_parse_faulty, HoldAt, ROLE as CODE_PARSE_ROLE,
};
pub use code::{
    available as code_available, catalog as catalog_with_code, graph_path as code_graph_path,
    register as register_code, CodeProvider, NameGuard, DEFAULT_GRAPH as DEFAULT_CODE_GRAPH,
};
pub use late::Listing;
pub use offline::misses_network;
pub use ranking::{rank_documents, tokenize, tool_search_text, SearchDocument};
pub use schema::{schema_to_type, schema_work, schema_work_until};
pub use seen::SeenFiles;
pub use service::{Launcher, Service, ServiceError, ServiceProgram, MAX_LINE_BYTES};

/// How a provider's tool touches the project's files; see [`ToolProvider::project_access`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectAccess {
    /// Neither reads nor writes project files (pure metadata such as discovery). No lock is held.
    None,
    /// Reads project files and changes nothing: the shared lock, like `fs.read`.
    Read,
    /// Creates, changes or removes project files, or runs programs: the exclusive lock, like
    /// `fs.write` and `exec`.
    Write,
}

/// Runs the tools of one [`Source`] that is not built in. Registered with [`ToolHost::with_provider`]
/// next to the entries it serves in the catalog.
///
/// The host runs every provider call through the same pipeline as a built-in one: `policy`,
/// then `budget`, then `call`; the result or error is redacted, the fields named by `truncate`
/// are cut, and the call is written to the audit log with `log_args`. A provider only decides
/// what is refused (return a `Violation`, see `ader_hooks::Violation`) and what the call does.
///
/// A provider is trusted ader code, so a panic in any of its methods is a bug, handled safely:
/// the call fails with a generic `ProviderPanic` error (the payload is not shown to the script),
/// it is audited like any failed call, and the provider is disabled for the rest of the task:
/// every later call of its tools fails at once with `ProviderDisabled`, also audited. Rust's
/// default panic hook still prints the payload to stderr (the user's terminal, not the model).
/// `log_args` and `truncate` run inside the same boundary as `policy`, `budget` and `call`.
///
/// Locking contract: a provider declares in [`ToolProvider::project_access`] how its tools touch the
/// project's files. The host holds the project lock in that mode from before `policy` until the
/// call is complete (`budget`, `call`, redaction and truncation included), exactly as for the
/// built-in tools, so a provider that writes waits for a running `exec` or `fs.write` and
/// is waited for by them. A provider that declares less than it does gets no protection and may
/// race with other host calls.
pub trait ToolProvider: Send + Sync {
    /// How the tool touches the project's files, which picks the project lock the host holds around
    /// the call. There is no default: a provider says what it does.
    fn project_access(&self, tool: &ToolEntry) -> ProjectAccess;

    /// Hard limits and argument checks; return a `Violation` to refuse. The host has already
    /// checked that `args` is an object. There is no default: a provider says what it allows.
    fn policy(&self, tool: &ToolEntry, args: &Value) -> Result<(), HostError>;

    /// Budget checks, after `policy`. Return `Ok(())` if the tool has none.
    fn budget(&self, tool: &ToolEntry, args: &Value) -> Result<(), HostError>;

    /// What the audit log records of the arguments. Must not contain file contents or secrets;
    /// the default records only the argument names.
    fn log_args(&self, _tool: &ToolEntry, args: &Value) -> Value {
        match args.as_object() {
            Some(map) => Value::Array(map.keys().cloned().map(Value::String).collect()),
            None => Value::Null,
        }
    }

    /// String fields of the result cut at `hooks.truncate_kb`, the full text going to a file.
    /// Return `&[]` only for a tool whose result is small by construction.
    fn truncate(&self, tool: &ToolEntry) -> &'static [TruncateField<'static>];

    /// For a tool whose result must be whole or refused: the hint of the `Violation` raised when the
    /// redacted, serialized result is over `hooks.truncate_kb`. `None`: results are cut as
    /// `truncate` says.
    fn refuse_over_limit(&self, _tool: &ToolEntry) -> Option<&'static str> {
        None
    }

    fn call(&self, tool: &ToolEntry, args: &Value, ctx: &CallContext<'_>) -> Result<Value, HostError>;

    /// The tools of one of the source's namespaces that was registered with
    /// [`ToolHost::with_late_namespaces`]. Called when a script first asks for them, and again after a
    /// failure. The host holds the project lock as [`ToolProvider::list_access`] says.
    fn list(&self, namespace: &[String], _ctx: &CallContext<'_>) -> Result<Listing, HostError> {
        Err(HostError::new(format!("the tools of `{}` cannot be listed", namespace.join("."))))
    }

    /// Like [`ToolProvider::project_access`], for [`ToolProvider::list`].
    fn list_access(&self, _namespace: &[String]) -> ProjectAccess {
        ProjectAccess::Write
    }
}

/// The function name the engine's `api()` calls the host with. Not an identifier, so no tool has it. It is also
/// what the audit log records, so a call of a tool called `api` is told apart from discovery.
const DISCOVERY: &str = "@api";
/// Names an "unknown host function" error lists.
const MAX_LISTED: usize = 20;

/// `stdout` and `stderr` are cut separately; stderr's keys carry a `stderr_` prefix.
const EXEC_TRUNCATE: [TruncateField<'static>; 2] =
    [TruncateField { field: "stdout", prefix: "" }, TruncateField { field: "stderr", prefix: "stderr_" }];

pub struct ToolHost {
    sandbox: Sandbox,
    seen: Arc<SeenFiles>,
    pipeline: Pipeline,
    limit: FileLimit,
    budgets: Arc<TaskBudgets>,
    deny: Arc<Deny>,
    programs: Vec<Program>,
    confinement: Arc<SandboxRuntime>,
    net: Net,
    exec_allowed: bool,
    /// Whether the task has MCP servers that are programs: some that belong in the sandbox, some that do not.
    servers: (bool, bool),
    /// Replaced as a whole when the tools of a late namespace become known.
    catalog: RwLock<Arc<SanitizedCatalog>>,
    late: Vec<Late>,
    /// Counts the calls that changed the project; see [`Launcher`].
    changes: Arc<AtomicU64>,
    /// Sources whose provider panicked; see [`ToolProvider`].
    disabled: Mutex<BTreeSet<Source>>,
    providers: BTreeMap<Source, Arc<dyn ToolProvider>>,
    lock: Arc<ProjectLock>,
    /// Runs after the budget step of every call, to hold a call there in tests.
    #[cfg(test)]
    after_budget: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    /// Runs when the discovery answer is built, before it is redacted and checked against the
    /// deadline, to let a test make the deadline pass or the task be cancelled at that point.
    #[cfg(test)]
    after_discovery: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

impl ToolHost {
    /// Fails when `project_root` cannot be resolved or an `allow` path cannot be resolved.
    /// `allow.exec` names are resolved against this process's `PATH` now, once.
    ///
    /// Programs run in an OS sandbox whose helper is this executable: its `main` must call
    /// [`ader_sandbox::dispatch`] first. Embedders that are not `ader` use
    /// [`ToolHost::with_sandbox_helper`].
    pub fn new(project_root: PathBuf, config: &Config, redactor: Redactor) -> io::Result<Self> {
        let search_path = std::env::var_os("PATH").unwrap_or_default();
        Self::with_search_path(project_root, config, redactor, &search_path)
    }

    /// Like [`ToolHost::new`] with an explicit PATH value. Entries that are empty, relative or
    /// inside the project are ignored, so a script cannot plant a program there and have it run.
    /// The programs get the same filtered list as their `PATH`.
    pub fn with_search_path(
        project_root: PathBuf,
        config: &Config,
        redactor: Redactor,
        search_path: &OsStr,
    ) -> io::Result<Self> {
        let mut sandbox = Sandbox::new(&project_root, &config.allow)?;
        if let Some(file) = &config.global_file {
            sandbox.protect_global_config(file).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("cannot protect the global config file {}: {e}", file.display()),
                )
            })?;
        }
        if let Some(floor) = &config.floor {
            sandbox.check_floor(floor).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        }
        let pipeline = Pipeline::from_config(sandbox.root(), &config.hooks, redactor);
        let dirs = exec::search_dirs(search_path, sandbox.root());
        let programs = exec::resolve_programs(&config.allow.exec, &dirs, sandbox.root());
        let helper = std::env::current_exe().unwrap_or_default();
        let root = sandbox.root().to_owned();
        let toolchains = Toolchains::new(&sandbox, &config.sandbox, &dirs);
        let net = Net::new(&config.allow.net, pipeline.redactor().clone());
        let catalog = if *pipeline.redactor() == Redactor::default() {
            SanitizedCatalog::builtin_for(config)
        } else {
            let plain = ToolCatalog::builtin().for_config(config).map_err(io::Error::other)?;
            Arc::new(plain.sanitized(pipeline.redactor()).map_err(io::Error::other)?)
        };
        Ok(Self {
            sandbox,
            seen: Arc::default(),
            pipeline,
            limit: FileLimit { kb: config.budget.max_file_kb },
            budgets: Arc::new(TaskBudgets::new(&config.budget)),
            deny: Arc::new(Deny::new(&config.hooks.deny, config.allow.env_files)),
            programs,
            catalog: RwLock::new(catalog),
            late: Vec::new(),
            changes: Arc::default(),
            disabled: Mutex::new(BTreeSet::new()),
            providers: BTreeMap::new(),
            // The root the sandbox resolved, so two hosts for one project cannot end up with two locks.
            lock: ProjectLock::for_root(&root),
            confinement: Arc::new(
                SandboxRuntime::new(
                    config.sandbox.backend,
                    root,
                    helper,
                    config.sandbox.bwrap_path.clone(),
                    dirs,
                )
                .with_net(&net, config.net_emptied)
                .with_git(config.sandbox.git)
                .with_advice(BwrapAdvice::new(config.global_file.as_deref(), search_path))
                .with_toolchains(toolchains),
            ),
            net,
            exec_allowed: !config.allow.exec.is_empty(),
            servers: {
                let has = |sandbox: bool| {
                    let programs = config.mcp.enabled().filter(|s| matches!(s.2, McpTransport::Stdio { .. }));
                    programs.map(|(_, server, _)| server.sandbox).any(|s| s == sandbox)
                };
                (has(true), has(false))
            },
            #[cfg(test)]
            after_budget: Mutex::new(None),
            #[cfg(test)]
            after_discovery: Mutex::new(None),
        })
    }

    fn confinement_mut(&mut self) -> &mut SandboxRuntime {
        Arc::get_mut(&mut self.confinement).expect("the sandbox is set up before a launcher is taken")
    }

    /// Starts programs that stay up between calls, by the rules of `exec`, for a provider. Take it after
    /// the sandbox is set up.
    pub fn launcher(&self) -> Launcher {
        Launcher {
            sb: self.sandbox.clone(),
            programs: self.programs.clone(),
            confinement: self.confinement.clone(),
            budgets: self.budgets.clone(),
            deny: self.deny.clone(),
            redactor: self.pipeline.redactor().clone(),
            changes: self.changes.clone(),
        }
    }

    /// Share the file versions already seen by this conversation across tasks.
    #[must_use]
    pub fn with_seen_files(mut self, seen: Arc<SeenFiles>) -> Self {
        self.confinement_mut().set_seen(seen.clone());
        self.seen = seen;
        self
    }

    /// Runs programs through `helper` instead of the current executable. `helper` must run
    /// [`ader_sandbox::dispatch`]; the `ader-sandbox-helper` binary of this crate does.
    #[must_use]
    pub fn with_sandbox_helper(mut self, helper: PathBuf) -> Self {
        self.confinement_mut().set_helper(helper);
        self
    }

    /// Gives programs that run without a sandbox (`backend = "off"`) a session of their own, so that they
    /// have no terminal. They then start through the helper too. Whether it is one is not checked, so
    /// only an executable that calls [`ader_sandbox::dispatch`] may ask for this; without it they are
    /// started directly.
    #[must_use]
    pub fn with_own_sessions(mut self) -> Self {
        self.confinement_mut().set_own_sessions();
        self
    }

    /// Uses this bubblewrap (checked like one found by itself: outside the project, owned by
    /// root or the user, not writable by others, not setuid) instead of the configured or the
    /// system one.
    #[must_use]
    pub fn with_bwrap(mut self, bwrap: PathBuf) -> Self {
        self.confinement_mut().set_bwrap(bwrap);
        self
    }

    /// Keeps staged changes and job files in `root` instead of the user cache directory. It must
    /// be outside the project.
    #[must_use]
    pub fn with_stage_root(mut self, root: PathBuf) -> Self {
        self.confinement_mut().set_stage_root(root);
        self
    }

    /// Limits entries in the task's repository search and each native write-root scan.
    #[must_use]
    pub fn with_scan_entries(mut self, entries: usize) -> Self {
        self.confinement_mut().set_scan_entries(entries);
        self.sandbox.index_limit = entries;
        self
    }

    /// Makes the native backend act as if the kernel enforced at most Landlock ABI `abi`. It can
    /// only restrict further: below ABI 9 programs cannot create UNIX sockets. For tests of what
    /// older kernels do; this one cannot be downgraded.
    #[must_use]
    pub fn with_landlock_abi_cap(mut self, abi: u8) -> Self {
        self.confinement_mut().set_landlock_abi_cap(abi);
        self
    }

    /// Set when programs may run but the sandbox is switched off (`[sandbox] backend = "off"`), whether scripts
    /// start them or the user's file names them as MCP servers. The caller should show it to the user.
    pub fn sandbox_warning(&self) -> Option<String> {
        let (kept, taken_out) = self.servers;
        if !self.confinement.is_off() || !(self.exec_allowed || kept || taken_out) {
            return None;
        }
        let named = |exec: bool, servers: Option<&str>| {
            let exec = exec.then_some("programs started by exec");
            exec.into_iter().chain(servers).collect::<Vec<_>>().join(" and ")
        };
        let programs = kept.then_some("MCP servers that are programs");
        let own = taken_out.then_some("MCP servers with `sandbox = false`");
        let (refused, run) = if self.confinement.is_net_limited() {
            (named(self.exec_allowed, programs), named(false, own))
        } else {
            (String::new(), named(self.exec_allowed, programs.or(own)))
        };
        let mut warning = "the OS sandbox is off ([sandbox] backend = \"off\")".to_owned();
        if !refused.is_empty() {
            warning += &format!(
                " and allow.net limits the network: {refused} are refused, because without the sandbox ader \
                 cannot hold them to that"
            );
        }
        if !run.is_empty() {
            let span = if self.exec_allowed && refused.is_empty() { "the call" } else { "the task" };
            let and = if refused.is_empty() { ":" } else { ";" };
            warning += &format!(
                "{and} {run} can read and write whatever you can, use the network and outlive {span}"
            );
        }
        Some(warning)
    }

    /// Set once a program ran under Landlock although `auto` prefers bubblewrap: the reason, and what programs
    /// cannot do therefore. The caller should show it to the user.
    pub fn sandbox_fallback(&self) -> Option<String> {
        const GUIDE: &str = "https://github.com/draht-dev/ader/blob/main/docs/sandbox.md";
        let commits = if self.confinement.misses_commits() {
            "They cannot commit either, although [sandbox] git is \"commit\": that takes bubblewrap"
        } else {
            ""
        };
        match self.confinement.fallback() {
            Some(why) => {
                let and = if commits.is_empty() { "" } else { ". " };
                Some(format!(
                    "programs run under Landlock and not in bubblewrap ({why}). They cannot create, rename or remove \
                     entries directly in the project folder{and}{commits}: {GUIDE}"
                ))
            }
            None if commits.is_empty() => None,
            None => Some(format!(
                "programs run under Landlock and cannot commit, although [sandbox] git is \"commit\": that takes \
                 bubblewrap: {GUIDE}"
            )),
        }
    }

    /// Checks `config.floor` against the resolved `allow` roots, as [`ToolHost::new`] does for
    /// every task. For callers that want to refuse a run up front. `Ok` without a floor.
    pub fn check_floor(project_root: &std::path::Path, config: &Config) -> Result<(), String> {
        let Some(floor) = &config.floor else { return Ok(()) };
        // A project that cannot be resolved at all is reported when the host is built.
        let Ok(sandbox) = Sandbox::new(project_root, &config.allow) else { return Ok(()) };
        sandbox.check_floor(floor)
    }

    /// Replaces the disk budget for spilled output, `exec` and provider results alike (default
    /// 256 MiB for the whole task).
    #[must_use]
    pub fn with_spill_budget(self, bytes: u64) -> Self {
        self.spills().set_budget(bytes);
        self
    }

    /// Replaces the tools scripts can call (default: the built-in ones). The same catalog should
    /// render the prompt prefix, so what the model is told is what can be called. Only a
    /// [`SanitizedCatalog`] is taken; one sanitized for other secrets than this host redacts is
    /// sanitized again for them, which fails like any sanitization.
    pub fn with_catalog(mut self, catalog: Arc<SanitizedCatalog>) -> Result<Self, CatalogError> {
        self.catalog = RwLock::new(if catalog.is_for(self.pipeline.redactor()) {
            catalog
        } else {
            Arc::new(catalog.sanitized(self.pipeline.redactor())?)
        });
        Ok(self)
    }

    /// Runs the catalog's tools of `source`.
    #[must_use]
    pub fn with_provider(mut self, source: Source, provider: Arc<dyn ToolProvider>) -> Self {
        self.providers.insert(source, provider);
        self
    }

    /// The tools known now.
    pub fn catalog(&self) -> Arc<SanitizedCatalog> {
        self.catalog.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Why the audit log is off for this run, if it is. The caller can report it once.
    pub fn audit_error(&self) -> Option<String> {
        self.pipeline.audit_error()
    }

    /// A permission problem that did not stop audit logging, once per task.
    pub fn take_audit_warning(&self) -> Option<String> {
        self.pipeline.take_audit_warning()
    }

    /// The repository search may reach its limit during a script. Report that once per task.
    pub fn take_git_warning(&self) -> Option<String> {
        self.sandbox.git.take_warning().map(|w| self.pipeline.redactor().redact_str(&w).into_owned())
    }

    /// What the user has to know about the programs that ran since the last call.
    pub fn take_notices(&self) -> Vec<String> {
        let mask = |text: String| self.pipeline.redactor().redact_str(&text).into_owned();
        self.confinement.take_notices().into_iter().map(mask).collect()
    }

    /// The host calls finished since the last call, and how many more were not kept.
    pub fn take_calls(&self) -> (Vec<HostCall>, u64) {
        self.pipeline.take_calls()
    }

    /// What the calls so far used of `read_mb`, `write_mb` and `exec_max`.
    pub fn budget_usage(&self) -> [BudgetUse; 3] {
        self.budgets.usage()
    }

    /// The lock every host call holds from its policy check to its end: exclusive for
    /// `fs.write`, `fs.remove`, `fs.rename` and `exec`, shared for `fs.read` and `fs.list`. Code
    /// that stages files for `exec` takes it the same way.
    pub fn project_lock(&self) -> &ProjectLock {
        &self.lock
    }

    /// The project lock in the mode `access` needs, waiting until the deadline, a cancel or a stop.
    fn hold(&self, access: ProjectAccess, ctx: &CallContext<'_>) -> Result<Held<'_>, LockError> {
        Ok(match access {
            ProjectAccess::None => (None, None),
            ProjectAccess::Read => {
                (Some(self.lock.shared_until_or(ctx.deadline, ctx.cancel, ctx.stop)?), None)
            }
            ProjectAccess::Write => {
                (None, Some(self.lock.exclusive_until_or(ctx.deadline, ctx.cancel, ctx.stop)?))
            }
        })
    }

    /// Runs `run` holding the project lock in the mode `function` needs; gives up when the
    /// deadline passes or the task is cancelled while waiting. An unknown function takes no lock.
    /// `run` sets the cell when it may have changed the project, whatever its result is.
    fn locked(
        &self,
        function: &str,
        ctx: &CallContext<'_>,
        run: impl FnOnce(&Cell<bool>) -> Result<Value, HostError>,
    ) -> Result<Value, HostError> {
        let access = match function {
            "fs.read" | "fs.list" => ProjectAccess::Read,
            "fs.write" | "fs.remove" | "fs.rename" | "exec" => ProjectAccess::Write,
            _ => ProjectAccess::None,
        };
        // A refusal is a call that did not run, and is audited like one.
        let refuse = |why| {
            let error = refusal(function, why);
            self.call_refused(function, ctx.seq, &error.message, ctx);
            error
        };
        let _held = self.hold(access, ctx).map_err(refuse)?;
        // The wait may have used up the time: a body must not start after the deadline or a cancel.
        if let Some(why) = lock_refusal(ctx) {
            return Err(refuse(why));
        }
        let changed = Cell::new(false);
        let result = run(&changed);
        if changed.get() {
            self.changes.fetch_add(1, Ordering::SeqCst);
        }
        result
    }

    /// Script output uses the same task directory as host output.
    pub fn spills(&self) -> &TaskSpills {
        self.pipeline.spills()
    }
}

/// A project lock hold, kept only for its `Drop`.
type Held<'a> = (Option<SharedGuard<'a>>, Option<ExclusiveGuard<'a>>);

fn lock_refusal(ctx: &CallContext<'_>) -> Option<LockError> {
    if ctx.is_cancelled() {
        Some(LockError::Cancelled)
    } else if Instant::now() >= ctx.deadline {
        Some(LockError::Deadline)
    } else {
        None
    }
}

fn not_started(function: &str, why: LockError) -> HostError {
    let why = match why {
        LockError::Deadline => "the time limit passed before it could act",
        LockError::Cancelled => "the task was cancelled before it could act",
    };
    HostError::new(format!("`{function}` was not started: {why}"))
}

fn refusal(function: &str, why: LockError) -> HostError {
    let why = match why {
        LockError::Deadline => "the time limit passed while it waited for other host calls",
        LockError::Cancelled => "the task was cancelled while it waited for other host calls",
    };
    HostError::new(format!("`{function}` was not started: {why}"))
}

impl Host for ToolHost {
    fn functions(&self) -> Vec<String> {
        self.callable()
    }

    fn call_number(&self) -> Option<u64> {
        Some(self.pipeline.next_seq())
    }

    fn call_refused(&self, function: &str, seq: Option<u64>, reason: &str, _ctx: &CallContext<'_>) {
        // Only a name the host knows is written down: the engine passes what the script called.
        if function != DISCOVERY && self.catalog().get(function).is_none() {
            return;
        }
        let _ = self.pipeline.run_prepared_until(
            function,
            || Ok(Prepared { log_args: Value::Null, truncate: &[], refuse_over_limit: None }),
            || Err::<(), _>(HostError::new(reason)),
            |()| Ok(()),
            |()| Ok(Value::Null),
            Until { stop: &|| false, seq },
        );
    }

    fn call_refused_unknown(&self, display: &str, seq: Option<u64>, reason: &str, _ctx: &CallContext<'_>) {
        // Written down too, so every refused call has its event and line, but under a label no
        // registered identifier can have: a name cut for display may spell another tool's.
        let label = format!("(unregistered) {display}");
        let _ = self.pipeline.run_prepared_until(
            &label,
            || Ok(Prepared { log_args: Value::Null, truncate: &[], refuse_over_limit: None }),
            || Err::<(), _>(HostError::new(reason)),
            |()| Ok(()),
            |()| Ok(Value::Null),
            Until { stop: &|| false, seq },
        );
    }

    fn call(&self, function: &str, args: Value, ctx: &CallContext<'_>) -> Result<Value, HostError> {
        // The discovery global, under a name no tool identifier can have, so a tool called `api`
        // is just another tool.
        if function == DISCOVERY {
            // The pipeline redacts the answer, and only then is it held to the size limit and given
            // its truncation marker: nothing redacts or cuts after that.
            let truncated = Cell::new(false);
            // Deadline and cancel are checked after the redaction too, as for a provider's call.
            let stop = || ctx.is_cancelled() || Instant::now() >= ctx.deadline;
            let answered = self.pipeline.run_prepared_until(
                DISCOVERY,
                || Ok(Prepared { log_args: Value::Null, truncate: &[], refuse_over_limit: None }),
                || Ok(()),
                |()| Ok(()),
                |()| {
                    let names =
                        args["names"].as_array().ok_or_else(|| HostError::new("api() expects names"))?;
                    let mut parts = self.list_for_api(names, ctx)?;
                    let (body, cut) = self.catalog().api_parts_until(names, &stop)?;
                    parts.push(body);
                    let body = parts.join("\n\n");
                    truncated.set(cut);
                    #[cfg(test)]
                    if let Some(hook) = &*self.after_discovery.lock().unwrap_or_else(|e| e.into_inner()) {
                        hook();
                    }
                    Ok(Value::String(body))
                },
                Until { stop: &stop, seq: ctx.seq },
            );
            return answered.map(|answer| match answer {
                Value::String(text) => Value::String(fit_answer(&text, truncated.get())),
                other => other,
            });
        }
        self.list_for_call(function, ctx)?;
        let catalog = self.catalog();
        let Some(entry) = catalog.get(function) else {
            let ids = self.callable();
            let shown: Vec<_> = ids.iter().take(MAX_LISTED).map(String::as_str).collect();
            let more = if ids.len() > MAX_LISTED { ", ..." } else { "" };
            return Err(HostError::new(format!(
                "unknown host function `{function}`. Available: {}{more}",
                shown.join(", ")
            )));
        };
        if entry.source == Source::Builtin {
            // Keyed by the name the source gave it, which a catalog never renames for a built-in.
            return self.call_builtin(&entry.key(), args, ctx);
        }
        let Some(provider) = self.providers.get(&entry.source) else {
            return Err(HostError::new(format!("no provider is registered for `{function}`")));
        };
        // Everything that runs provider code, including the audit arguments and the truncation
        // fields, is inside the pipeline's boundary, so a failure there is an audited error.
        let stop = || ctx.is_cancelled() || Instant::now() >= ctx.deadline;
        // Taken in the policy step, so the declaration is read inside the failure boundary, and
        // kept until the result has been processed.
        let held = RefCell::new(None);
        self.pipeline.run_prepared_until(
            function,
            || {
                self.guard(&entry.source, function, || Prepared {
                    log_args: provider.log_args(entry, &args),
                    truncate: provider.truncate(entry),
                    refuse_over_limit: provider.refuse_over_limit(entry),
                })
            },
            || {
                if !args.is_object() {
                    return Err(HostError::new(format!("`{function}` takes one argument object")));
                }
                let access = self.guard(&entry.source, function, || provider.project_access(entry))?;
                *held.borrow_mut() = Some(self.hold(access, ctx).map_err(|why| refusal(function, why))?);
                self.guard(&entry.source, function, || provider.policy(entry, &args))?
            },
            |()| self.guard(&entry.source, function, || provider.budget(entry, &args))?,
            |()| {
                // Budget may have taken long enough for a cancel or the deadline to come.
                if let Some(why) = lock_refusal(ctx) {
                    return Err(not_started(function, why));
                }
                self.guard(&entry.source, function, || provider.call(entry, &args, ctx))?
            },
            Until { stop: &stop, seq: ctx.seq },
        )
    }
}

impl ToolHost {
    /// Runs provider code. A panic is an error of this call without the payload (it may hold
    /// anything the provider saw, and the script must not read it), and the provider's source is
    /// disabled for the rest of the task: its state is unknown after a panic, so later calls fail at
    /// once with `ProviderDisabled`, audited like any call. Rust's default panic hook still prints
    /// the payload to stderr, the user's terminal. A provider panic is a bug of ader's own code,
    /// so the payload's destructor is trusted not to panic.
    fn guard<T>(&self, source: &Source, function: &str, f: impl FnOnce() -> T) -> Result<T, HostError> {
        let disabled = || self.disabled.lock().unwrap_or_else(PoisonError::into_inner);
        if disabled().contains(source) {
            let mut err = HostError::new(format!(
                "the tool provider for `{function}` panicked earlier and is disabled for this task"
            ));
            err.name = "ProviderDisabled".into();
            return Err(err);
        }
        catch_unwind(AssertUnwindSafe(f)).map_err(|_| {
            disabled().insert(source.clone());
            let mut err = HostError::new(format!(
                "host function `{function}` panicked; its tool provider is disabled for this task"
            ));
            err.name = "ProviderPanic".into();
            err
        })
    }
}

impl ToolHost {
    /// The pipeline with the deny patterns after the budget, and with a last look at cancel and
    /// deadline before the body: the body is the side effect, and the checks may have taken long
    /// enough for either to have come. What `budget` holds goes to the body, or back to the budget
    /// when the call ends before it.
    fn run<P, R>(
        &self,
        ctx: &CallContext<'_>,
        call: &Call<'_>,
        policy: impl FnOnce() -> Result<P, HostError>,
        budget: impl FnOnce(&P) -> Result<R, HostError>,
        deny: impl FnOnce(&P) -> Result<(), HostError>,
        body: impl FnOnce(P, R) -> Result<Value, HostError>,
    ) -> Result<Value, HostError> {
        self.run_noted(ctx, call, &RefCell::default(), policy, budget, deny, body)
    }

    /// `noted`: see [`Pipeline::run_noted`].
    #[allow(clippy::too_many_arguments)]
    fn run_noted<P, R>(
        &self,
        ctx: &CallContext<'_>,
        call: &Call<'_>,
        noted: &RefCell<serde_json::Map<String, Value>>,
        policy: impl FnOnce() -> Result<P, HostError>,
        budget: impl FnOnce(&P) -> Result<R, HostError>,
        deny: impl FnOnce(&P) -> Result<(), HostError>,
        body: impl FnOnce(P, R) -> Result<Value, HostError>,
    ) -> Result<Value, HostError> {
        let function = call.function;
        let held = RefCell::new(None);
        self.pipeline.run_noted(
            ctx.seq,
            call,
            noted,
            || {
                if matches!(function, "fs.write" | "fs.remove" | "fs.rename") {
                    self.sandbox.git.ensure(&self.sandbox, ctx, function)?;
                }
                policy()
            },
            |p| {
                *held.borrow_mut() = Some(budget(p)?);
                deny(p)?;
                #[cfg(test)]
                if let Some(hook) = &*self.after_budget.lock().unwrap_or_else(|e| e.into_inner()) {
                    hook();
                }
                Ok(())
            },
            |p| {
                if let Some(why) = lock_refusal(ctx) {
                    return Err(not_started(function, why));
                }
                match held.take() {
                    Some(held) => body(p, held),
                    None => Err(HostError::new(format!("`{function}` has no budget"))),
                }
            },
        )
    }

    fn call_builtin(&self, function: &str, args: Value, ctx: &CallContext<'_>) -> Result<Value, HostError> {
        self.locked(function, ctx, |changed| self.dispatch(function, args, ctx, changed))
    }

    /// `changed`: see [`ToolHost::locked`]. A call that a rule, a budget or a deny pattern refuses never gets to
    /// where it is set.
    fn dispatch(
        &self,
        function: &str,
        args: Value,
        ctx: &CallContext<'_>,
        changed: &Cell<bool>,
    ) -> Result<Value, HostError> {
        let sb = &self.sandbox;
        let (limit, budgets, deny) = (self.limit, &self.budgets, &self.deny);
        let raw = |name: &str| args.get(name).and_then(Value::as_str).unwrap_or(".");
        let call = |spec: &Spec, truncate| Call {
            function,
            log_args: args::log_args(spec, &args, self.pipeline.redactor()),
            truncate,
        };
        // Every network connection of a call gets a line of its own.
        let record = |connection: Record| connection.write(&self.pipeline);
        match function {
            "fs.read" => self.run(
                ctx,
                &call(&fs::READ, &[]),
                || fs::read_policy(sb, &args),
                |r| fs::read_budget(limit, &budgets.read, r),
                |r| deny.path(sb, raw("path"), &r.path),
                |r, held| fs::read_body(limit, self.pipeline.redactor(), &self.seen, r, held),
            ),
            "fs.write" => self.run(
                ctx,
                &call(&fs::WRITE, &[]),
                || fs::write_policy(sb, &args),
                |r| fs::write_budget(limit, &budgets.write, r),
                |r| deny.path(sb, raw("path"), &r.path),
                |r, held| fs::write_body(&self.seen, r, held, changed),
            ),
            "fs.remove" => self.run(
                ctx,
                &call(&fs::REMOVE, &[]),
                || fs::remove_policy(sb, &args),
                |_| Ok(()),
                |r| deny.removed(sb, raw("path"), &r.path),
                |r, ()| {
                    let result = fs::remove_body(&self.seen, r);
                    changed.set(result.is_ok());
                    result
                },
            ),
            "fs.rename" => self.run(
                ctx,
                &call(&fs::RENAME, &[]),
                || fs::rename_policy(sb, &args),
                |_| Ok(()),
                |r| deny.renamed(sb, (raw("from"), &r.from), (raw("to"), &r.to), ctx),
                |r, ()| fs::rename_body(sb, &self.seen, r, changed),
            ),
            "fs.list" => self.run(
                ctx,
                &call(&fs::LIST, &[]),
                || fs::list_policy(sb, &args),
                |_| Ok(()),
                |r| deny.path(sb, raw("path"), &r.path),
                |r, ()| {
                    let listing = deny.listing(sb, raw("path"), &r.path);
                    fs::list_body(sb, r, listing, ctx)
                },
            ),
            "net.fetch" => self.run(
                ctx,
                // The function cuts its result itself: a body that cannot be kept whole is an error.
                &Call { function, log_args: net_fetch::log_args(&args), truncate: &[] },
                || net_fetch::policy(&self.net, &args),
                |_| Ok(()),
                |_| Ok(()),
                |r, ()| {
                    let keep = Keep { max_bytes: self.pipeline.truncate_bytes(), files: self.spills() };
                    net_fetch::body(r, &self.net, &keep, &record, ctx)
                },
            ),
            "exec" => {
                let noted = RefCell::default();
                let env = ExecEnv {
                    files: self.spills(),
                    redactor: self.pipeline.redactor(),
                    truncate_bytes: self.pipeline.truncate_bytes(),
                    spill: self.spills().budget(),
                    sb,
                    sandbox: &self.confinement,
                    deny,
                    net: &self.net,
                    record: &record,
                    changed,
                    noted: &noted,
                };
                self.run_noted(
                    ctx,
                    &call(&exec::EXEC, &EXEC_TRUNCATE),
                    &noted,
                    || {
                        let req = exec::policy(sb, &self.programs, &self.confinement, &args)?;
                        if !self.confinement.is_off() {
                            sb.git.ensure(sb, ctx, function)?;
                        }
                        Ok(req)
                    },
                    |r| exec::budget(&budgets.exec, r),
                    |r| deny.command(&r.cmd, &r.args),
                    |r, held| exec::body(r, &env, ctx, held),
                )
            }
            other => Err(HostError::new(format!("`{other}` has no built-in implementation"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::json;

    use super::*;

    /// A write is paused between its policy check and its body while a rename that would make
    /// the write's target protected is started. The rename must wait for the write to finish.
    #[test]
    fn a_mutation_cannot_land_between_policy_and_body() {
        use std::sync::atomic::AtomicBool;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // `staging/data` is a git directory, so once it is renamed to `live/data` it is protected.
        std::fs::create_dir_all(root.join("staging/data/HEAD")).unwrap();
        let host = ToolHost::new(root.to_path_buf(), &Config::default(), Redactor::default()).unwrap();
        let cancel = AtomicBool::new(false);
        let ctx = CallContext::new(Instant::now() + Duration::from_secs(30), &cancel);
        let (paused, at_pause) = mpsc::channel::<()>();
        let (resume, resumed) = mpsc::channel::<()>();
        let (go, going) = mpsc::channel::<()>();
        let going = std::sync::Mutex::new(going);
        let (renamed, rename_done) = mpsc::channel::<()>();
        let write_args = json!({"path": "live/data/note", "content": "note"});
        // The write itself goes through the public `call`, which must take the lock; the hook
        // pauses it once, between its budget and its body, and lets every later call through.
        let first = std::sync::atomic::AtomicBool::new(true);
        let (paused, resumed) = (std::sync::Mutex::new(paused), std::sync::Mutex::new(resumed));
        *host.after_budget.lock().unwrap() = Some(Box::new(move || {
            if first.swap(false, std::sync::atomic::Ordering::SeqCst) {
                paused.lock().unwrap().send(()).unwrap();
                resumed.lock().unwrap().recv_timeout(Duration::from_secs(10)).unwrap();
            }
        }));

        std::thread::scope(|scope| {
            let writer = scope.spawn(|| host.call("fs.write", write_args.clone(), &ctx));
            let renamer = scope.spawn(|| {
                going.lock().unwrap().recv().unwrap();
                let result = host.call("fs.rename", json!({"from": "staging", "to": "live"}), &ctx);
                renamed.send(()).unwrap();
                result
            });
            at_pause.recv_timeout(Duration::from_secs(10)).unwrap();
            go.send(()).unwrap();
            assert!(
                rename_done.recv_timeout(Duration::from_millis(300)).is_err(),
                "the rename ran between the write's policy check and its body"
            );
            resume.send(()).unwrap();
            let written = writer.join().unwrap();
            assert!(written.is_ok(), "{written:?}");
            renamer.join().unwrap().ok();
        });
        assert!(root.join("live/data/note").exists());
    }

    #[test]
    fn calls_wait_for_the_lock_only_until_their_deadline_or_cancel() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let host = ToolHost::new(dir.path().to_path_buf(), &Config::default(), Redactor::default()).unwrap();
        let cancel = AtomicBool::new(false);
        let ctx = CallContext::new(Instant::now() + Duration::from_millis(100), &cancel);
        let _held = host.project_lock().exclusive();
        let error = host.call("fs.list", json!({"path": "."}), &ctx).unwrap_err();
        assert!(error.message.contains("time limit passed while it waited"), "{error:?}");
        let error = host.call("fs.write", json!({"path": "a", "content": "b"}), &ctx).unwrap_err();
        assert!(error.message.contains("was not started"), "{error:?}");
        cancel.store(true, Ordering::SeqCst);
        let far = CallContext::new(Instant::now() + Duration::from_secs(60), &cancel);
        let error = host.call("fs.read", json!({"path": "a"}), &far).unwrap_err();
        assert!(error.message.contains("cancelled while it waited"), "{error:?}");
    }

    /// A call the project lock refused did not run, and the audit log says so: one line each, with
    /// the numbers the calls were given.
    #[test]
    fn a_call_the_project_lock_refused_is_in_the_audit_log() {
        use std::sync::atomic::AtomicBool;
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let host = ToolHost::new(dir.path().to_path_buf(), &Config::default(), Redactor::default()).unwrap();
        let cancel = AtomicBool::new(false);
        let mut ctx = CallContext::new(Instant::now() + Duration::from_millis(100), &cancel);
        let _held = host.project_lock().exclusive();
        ctx.seq = Some(7);
        host.call("fs.list", json!({"path": "."}), &ctx).unwrap_err();
        ctx.seq = Some(8);
        host.call("fs.write", json!({"path": "a", "content": "b"}), &ctx).unwrap_err();
        let log = std::fs::read_to_string(dir.path().join(".ader/audit.jsonl")).unwrap();
        let lines: Vec<Value> = log.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let seen: Vec<(String, u64, String)> = lines
            .iter()
            .map(|l| {
                (
                    l["function"].as_str().unwrap().to_owned(),
                    l["seq"].as_u64().unwrap(),
                    l["outcome"].to_string(),
                )
            })
            .collect();
        assert_eq!(
            seen,
            [("fs.list".into(), 7, "\"error\"".into()), ("fs.write".into(), 8, "\"error\"".into())],
            "{log}"
        );
    }

    #[test]
    fn a_cancelled_or_expired_call_writes_nothing_even_with_a_free_lock() {
        use std::sync::atomic::AtomicBool;
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let host = ToolHost::new(dir.path().to_path_buf(), &Config::default(), Redactor::default()).unwrap();
        let args = json!({"path": "out.txt", "content": "x"});
        let cancelled = AtomicBool::new(true);
        let ctx = CallContext::new(Instant::now() + Duration::from_secs(60), &cancelled);
        assert!(host.call("fs.write", args.clone(), &ctx).is_err());
        let live = AtomicBool::new(false);
        let expired = CallContext::new(Instant::now(), &live);
        assert!(host.call("fs.write", args, &expired).is_err());
        assert!(!dir.path().join("out.txt").exists());
    }

    /// Policy and budget can take any time; whatever came due meanwhile must stop the write, which
    /// is the call's side effect. The injected step runs after the budget and ends only when the
    /// event it stands for has happened.
    #[test]
    fn a_cancel_or_deadline_that_comes_after_the_budget_stops_the_write() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        let args = json!({"path": "out.txt", "content": "x"});
        for cancel_comes in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let host =
                ToolHost::new(dir.path().to_path_buf(), &Config::default(), Redactor::default()).unwrap();
            let cancel = Arc::new(AtomicBool::new(false));
            // Far enough that the call reaches the hook first, whatever the machine is doing.
            let near = Instant::now() + Duration::from_secs(2);
            let deadline = if cancel_comes { Instant::now() + Duration::from_secs(60) } else { near };
            let flag = cancel.clone();
            let ran = Arc::new(AtomicBool::new(false));
            let hook_ran = ran.clone();
            *host.after_budget.lock().unwrap() = Some(Box::new(move || {
                hook_ran.store(true, Ordering::SeqCst);
                if cancel_comes {
                    flag.store(true, Ordering::SeqCst);
                } else {
                    while Instant::now() < near {
                        std::thread::yield_now();
                    }
                }
            }));
            let error =
                host.call("fs.write", args.clone(), &CallContext::new(deadline, &cancel)).unwrap_err();
            // The refusal of the check after the budget, not one of the wait for the lock.
            assert!(
                ran.load(Ordering::SeqCst),
                "cancel_comes={cancel_comes}: the call never reached the hook"
            );
            assert!(error.message.contains("before it could act"), "cancel_comes={cancel_comes}: {error:?}");
            assert!(!dir.path().join("out.txt").exists(), "cancel_comes={cancel_comes}");
        }
    }

    /// Redaction of the answer can take long; whatever comes due before it is done must fail the
    /// call, and the answer must not be returned as a success. The hook stands for that time.
    #[test]
    fn discovery_is_not_a_success_when_the_deadline_or_a_cancel_comes_after_the_answer_is_built() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        for cancel_comes in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let host =
                ToolHost::new(dir.path().to_path_buf(), &Config::default(), Redactor::default()).unwrap();
            let cancel = Arc::new(AtomicBool::new(false));
            let near = Instant::now() + Duration::from_millis(300);
            let deadline = if cancel_comes { Instant::now() + Duration::from_secs(60) } else { near };
            let flag = cancel.clone();
            *host.after_discovery.lock().unwrap() = Some(Box::new(move || {
                if cancel_comes {
                    flag.store(true, Ordering::SeqCst);
                } else {
                    while Instant::now() < near {
                        std::thread::yield_now();
                    }
                }
            }));
            let ctx = CallContext::new(deadline, &cancel);
            let error = host.call("@api", json!({"names": ["fs.read"]}), &ctx).unwrap_err();
            assert!(
                error.message.contains("deadline passed or the task was cancelled"),
                "cancel_comes={cancel_comes}: {}",
                error.message
            );
        }
        // Without it the same call succeeds.
        let dir = tempfile::tempdir().unwrap();
        let host = ToolHost::new(dir.path().to_path_buf(), &Config::default(), Redactor::default()).unwrap();
        let cancel = AtomicBool::new(false);
        let ctx = CallContext::new(Instant::now() + Duration::from_secs(60), &cancel);
        assert!(host.call("@api", json!({"names": ["fs.read"]}), &ctx).is_ok());
    }

    #[test]
    fn two_hosts_on_one_root_exclude_each_other() {
        use std::sync::atomic::AtomicBool;
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let first = ToolHost::new(dir.path().to_path_buf(), &Config::default(), Redactor::default()).unwrap();
        let second =
            ToolHost::new(dir.path().to_path_buf(), &Config::default(), Redactor::default()).unwrap();
        // One lock for the one project, not one per host.
        assert!(Arc::ptr_eq(&first.lock, &second.lock));
        let cancel = AtomicBool::new(false);
        let _held = first.project_lock().exclusive();
        // A live context that waits for the lock: the refusal is the lock's own, at the deadline.
        let ctx = CallContext::new(Instant::now() + Duration::from_millis(300), &cancel);
        let error = second.call("fs.list", json!({"path": "."}), &ctx).unwrap_err();
        assert!(error.message.contains("time limit passed while it waited"), "{error:?}");
    }

    #[test]
    fn declarations_name_every_host_function() {
        let dir = tempfile::tempdir().unwrap();
        let host = ToolHost::new(dir.path().to_path_buf(), &Config::default(), Redactor::default()).unwrap();
        let text = host.catalog().declarations(Config::default().budget.declaration_tokens);
        for name in host.functions() {
            let method = name.rsplit('.').next().unwrap_or(&name);
            assert!(text.contains(&format!("{method}(args")), "{name} is not declared");
            if let Some((object, _)) = name.split_once('.') {
                assert!(text.contains(&format!("{object}: {{")), "{object} is not declared");
            }
        }
    }

    #[test]
    fn builtin_names_and_argument_keys_match_the_host() {
        let catalog = ToolCatalog::builtin();
        let ids: BTreeSet<_> = catalog.ids().into_iter().collect();
        let expected = ["fs.read", "fs.write", "fs.remove", "fs.rename", "fs.list", "exec"];
        assert_eq!(ids, expected.iter().map(|s| (*s).to_owned()).collect());
        for spec in [fs::READ, fs::WRITE, fs::LIST, fs::RENAME, fs::REMOVE, exec::EXEC] {
            let entry = catalog.get(spec.function).unwrap();
            let keys: BTreeSet<_> = entry
                .signatures()
                .flat_map(|sig| {
                    sig.input_schema["properties"].as_object().unwrap().keys().cloned().collect::<Vec<_>>()
                })
                .collect();
            let known: BTreeSet<_> = spec.known.iter().map(|k| (*k).to_owned()).collect();
            assert_eq!(keys, known, "{}", spec.function);
        }
    }
}
