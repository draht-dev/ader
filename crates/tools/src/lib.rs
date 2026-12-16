//! Host functions the model's scripts can call: `fs.read`, `fs.write`, `fs.remove`,
//! `fs.rename`, `fs.list` and `exec`, each behind the [`ader_hooks::Pipeline`].
//!
//! A function returns complete data or a typed error; partial data only when the script asked
//! for a part, and then marked in a field. Programs started by `exec` run in an OS sandbox
//! (see the `ader-sandbox` crate) unless `[sandbox] backend = "off"`.

mod args;
mod catalog;
mod code;
mod discovery;
mod exec;
mod fs;
mod gitconfig;
mod lock;
mod names;
mod paths;
mod prefix;
mod ranking;
mod render;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod reopen;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
#[path = "reopen_unsupported.rs"]
mod reopen;
mod sandbox;
mod schema;
mod stage;

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use ader_config::Config;
use ader_engine::{CallContext, Host, HostError};
pub use ader_hooks::TruncateField;
use ader_hooks::{Call, HostCall, Pipeline, Prepared, Redactor, TaskSpills};
use serde_json::Value;

use crate::args::Spec;
use crate::discovery::fit_answer;
use crate::exec::{ExecEnv, Program};
use crate::fs::FileLimit;
use crate::lock::ProjectLock;
use crate::paths::Sandbox;
use crate::sandbox::SandboxRuntime;

pub use catalog::{
    CatalogBuilder, CatalogError, Namespace, NamespaceInfo, SanitizedCatalog, Signature, Source, ToolCatalog,
    ToolEntry, MAX_CATALOG_TEXT_BYTES, MAX_DESCRIPTION_BYTES, MAX_INSTRUCTIONS_BYTES, MAX_NAMESPACE_DEPTH,
    MAX_SCHEMA_DEPTH,
};
pub use code::worker::{
    dispatch as code_parse_dispatch, dispatch_faulty as code_parse_faulty, ROLE as CODE_PARSE_ROLE,
};
pub use code::{
    available as code_available, catalog as catalog_with_code, graph_path as code_graph_path,
    register as register_code, CodeProvider, DEFAULT_GRAPH as DEFAULT_CODE_GRAPH,
};
pub use ranking::{rank_documents, tokenize, tool_search_text, SearchDocument};
pub use schema::{schema_to_type, schema_work, schema_work_until};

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
pub trait ToolProvider: Send + Sync {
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
    pipeline: Pipeline,
    limit: FileLimit,
    programs: Vec<Program>,
    confinement: SandboxRuntime,
    exec_allowed: bool,
    /// Taken by `exec` for a whole call and by the host functions that change files.
    project_lock: ProjectLock,
    catalog: Arc<SanitizedCatalog>,
    /// Sources whose provider panicked; see [`ToolProvider`].
    disabled: Mutex<BTreeSet<Source>>,
    providers: BTreeMap<Source, Arc<dyn ToolProvider>>,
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
        let catalog = if *pipeline.redactor() == Redactor::default() {
            SanitizedCatalog::builtin()
        } else {
            Arc::new(ToolCatalog::builtin().sanitized(pipeline.redactor()).map_err(io::Error::other)?)
        };
        Ok(Self {
            sandbox,
            pipeline,
            limit: FileLimit { kb: config.budget.max_file_kb },
            programs,
            catalog,
            disabled: Mutex::new(BTreeSet::new()),
            providers: BTreeMap::new(),
            confinement: SandboxRuntime::new(
                config.sandbox.backend,
                root,
                helper,
                config.sandbox.bwrap_path.clone(),
                dirs,
            ),
            exec_allowed: !config.allow.exec.is_empty(),
            project_lock: ProjectLock::default(),
        })
    }

    /// Runs programs through `helper` instead of the current executable. `helper` must run
    /// [`ader_sandbox::dispatch`]; the `ader-sandbox-helper` binary of this crate does.
    #[must_use]
    pub fn with_sandbox_helper(mut self, helper: PathBuf) -> Self {
        self.confinement.set_helper(helper);
        self
    }

    /// Uses this bubblewrap (checked like one found by itself: outside the project, owned by
    /// root or the user, not writable by others, not setuid) instead of the configured or the
    /// system one.
    #[must_use]
    pub fn with_bwrap(mut self, bwrap: PathBuf) -> Self {
        self.confinement.set_bwrap(bwrap);
        self
    }

    /// Keeps staged changes and job files in `root` instead of the user cache directory. It must
    /// be outside the project.
    #[must_use]
    pub fn with_stage_root(mut self, root: PathBuf) -> Self {
        self.confinement.set_stage_root(root);
        self
    }

    /// Limits how many directory entries the native sandbox may look at per call.
    #[must_use]
    pub fn with_scan_entries(mut self, entries: usize) -> Self {
        self.confinement.set_scan_entries(entries);
        self
    }

    /// Makes the native backend act as if the kernel enforced at most Landlock ABI `abi`. It can
    /// only restrict further: below ABI 9 programs cannot create UNIX sockets. For tests of what
    /// older kernels do; this one cannot be downgraded.
    #[must_use]
    pub fn with_landlock_abi_cap(mut self, abi: u8) -> Self {
        self.confinement.set_landlock_abi_cap(abi);
        self
    }

    /// Set when programs may run but the sandbox is switched off (`[sandbox] backend = "off"`).
    /// The caller should show it to the user.
    pub fn sandbox_warning(&self) -> Option<String> {
        (self.exec_allowed && self.confinement.is_off()).then(|| {
            "the OS sandbox is off ([sandbox] backend = \"off\"): programs started by exec can read and \
             write whatever you can, use the network and outlive the call"
                .to_owned()
        })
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
        self.catalog = if catalog.is_for(self.pipeline.redactor()) {
            catalog
        } else {
            Arc::new(catalog.sanitized(self.pipeline.redactor())?)
        };
        Ok(self)
    }

    /// Runs the catalog's tools of `source`.
    #[must_use]
    pub fn with_provider(mut self, source: Source, provider: Arc<dyn ToolProvider>) -> Self {
        self.providers.insert(source, provider);
        self
    }

    pub fn catalog(&self) -> &Arc<SanitizedCatalog> {
        &self.catalog
    }

    /// Why the audit log is off for this run, if it is. The caller can report it once.
    pub fn audit_error(&self) -> Option<String> {
        self.pipeline.audit_error()
    }

    /// The host calls finished since the last call, and how many more were not kept.
    pub fn take_calls(&self) -> (Vec<HostCall>, u64) {
        self.pipeline.take_calls()
    }

    /// Script output uses the same task directory as host output.
    pub fn spills(&self) -> &TaskSpills {
        self.pipeline.spills()
    }
}

impl Host for ToolHost {
    fn functions(&self) -> Vec<String> {
        self.catalog.ids()
    }

    fn call(&self, function: &str, args: Value, ctx: &CallContext<'_>) -> Result<Value, HostError> {
        // The discovery global, under a name no tool identifier can have, so a tool called `api`
        // is just another tool.
        if function == DISCOVERY {
            // The pipeline redacts the answer, and only then is it held to the size limit and given
            // its truncation marker: nothing redacts or cuts after that.
            let truncated = Cell::new(false);
            // Deadline and cancel are checked after the redaction too, as for a provider's call.
            let stop = || ctx.cancel.load(Ordering::Relaxed) || Instant::now() >= ctx.deadline;
            let answered = self.pipeline.run_prepared_until(
                DISCOVERY,
                || Ok(Prepared { log_args: Value::Null, truncate: &[], refuse_over_limit: None }),
                || Ok(()),
                |()| Ok(()),
                |()| {
                    let names =
                        args["names"].as_array().ok_or_else(|| HostError::new("api() expects names"))?;
                    let (body, cut) = self.catalog.api_parts_until(names, &stop)?;
                    truncated.set(cut);
                    Ok(Value::String(body))
                },
                &stop,
            );
            return answered.map(|answer| match answer {
                Value::String(text) => Value::String(fit_answer(&text, truncated.get())),
                other => other,
            });
        }
        let Some(entry) = self.catalog.get(function) else {
            let ids = self.catalog.ids();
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
        let stop = || ctx.cancel.load(Ordering::Relaxed) || Instant::now() >= ctx.deadline;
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
                self.guard(&entry.source, function, || provider.policy(entry, &args))?
            },
            |()| self.guard(&entry.source, function, || provider.budget(entry, &args))?,
            |()| self.guard(&entry.source, function, || provider.call(entry, &args, ctx))?,
            &stop,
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
    fn call_builtin(&self, function: &str, args: Value, ctx: &CallContext<'_>) -> Result<Value, HostError> {
        let sb = &self.sandbox;
        // Held from the policy check to the end of the body: the policy reads the project, and exec
        // applies its staged changes at the end.
        let _shared;
        let _exclusive;
        match function {
            "fs.read" | "fs.list" => _shared = Some(self.project_lock.shared(ctx)?),
            _ => _exclusive = Some(self.project_lock.exclusive(ctx)?),
        }
        let limit = self.limit;
        let call = |spec: &Spec, truncate| Call {
            function,
            log_args: args::log_args(spec, &args, self.pipeline.redactor()),
            truncate,
        };
        match function {
            "fs.read" => self.pipeline.run(
                &call(&fs::READ, &[]),
                || fs::read_policy(sb, &args),
                |r| fs::read_budget(limit, r),
                |r| fs::read_body(limit, self.pipeline.redactor(), r),
            ),
            "fs.write" => self.pipeline.run(
                &call(&fs::WRITE, &[]),
                || fs::write_policy(sb, &args),
                |r| fs::write_budget(limit, r),
                fs::write_body,
            ),
            "fs.remove" => self.pipeline.run(
                &call(&fs::REMOVE, &[]),
                || fs::remove_policy(sb, &args),
                |_| Ok(()),
                fs::remove_body,
            ),
            "fs.rename" => self.pipeline.run(
                &call(&fs::RENAME, &[]),
                || fs::rename_policy(sb, &args),
                |_| Ok(()),
                fs::rename_body,
            ),
            "fs.list" => self.pipeline.run(
                &call(&fs::LIST, &[]),
                || fs::list_policy(sb, &args),
                |_| Ok(()),
                |r| fs::list_body(sb, r, ctx),
            ),
            "exec" => {
                let env = ExecEnv {
                    files: self.spills(),
                    redactor: self.pipeline.redactor(),
                    truncate_bytes: self.pipeline.truncate_bytes(),
                    spill: self.spills().budget(),
                    sb,
                    sandbox: &self.confinement,
                };
                self.pipeline.run(
                    &call(&exec::EXEC, &EXEC_TRUNCATE),
                    || exec::policy(sb, &self.programs, &self.confinement, &args),
                    |_| Ok(()),
                    |r| exec::body(r, &env, ctx),
                )
            }
            other => Err(HostError::new(format!("`{other}` has no built-in implementation"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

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
