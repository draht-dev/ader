//! Host functions the model's scripts can call: `fs.read`, `fs.write`, `fs.remove`,
//! `fs.rename`, `fs.list` and `exec`, each behind the [`ader_hooks::Pipeline`].
//!
//! A function returns complete data or a typed error; partial data only when the script asked
//! for a part, and then marked in a field. Programs started by `exec` run in an OS sandbox
//! (see the `ader-sandbox` crate) unless `[sandbox] backend = "off"`.

mod args;
mod exec;
mod fs;
mod gitconfig;
mod lock;
mod paths;
mod reopen;
mod sandbox;
mod stage;

use std::ffi::OsStr;
use std::io;
use std::path::PathBuf;

use ader_config::Config;
use ader_engine::{CallContext, Host, HostError};
use ader_hooks::{Call, Pipeline, Redactor, TaskSpills, TruncateField};
use serde_json::Value;

use crate::args::Spec;
use crate::exec::{ExecEnv, Program, SpillBudget, DEFAULT_SPILL_BUDGET};
use crate::fs::FileLimit;
use crate::lock::ProjectLock;
use crate::paths::Sandbox;
use crate::sandbox::SandboxRuntime;

/// TypeScript declarations of the host functions, for the system prompt. Hand-written; the
/// test below only checks that every function is named.
pub const DECLARATIONS: &str = include_str!("declarations.d.ts");

const FUNCTIONS: [&str; 6] = ["fs.read", "fs.write", "fs.remove", "fs.rename", "fs.list", "exec"];

/// `stdout` and `stderr` are cut separately; stderr's keys carry a `stderr_` prefix.
const EXEC_TRUNCATE: [TruncateField<'static>; 2] =
    [TruncateField { field: "stdout", prefix: "" }, TruncateField { field: "stderr", prefix: "stderr_" }];

pub struct ToolHost {
    sandbox: Sandbox,
    pipeline: Pipeline,
    limit: FileLimit,
    programs: Vec<Program>,
    spill: SpillBudget,
    confinement: SandboxRuntime,
    exec_allowed: bool,
    /// Taken by `exec` for a whole call and by the host functions that change files.
    project_lock: ProjectLock,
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
        let sandbox = Sandbox::new(&project_root, &config.allow)?;
        let pipeline = Pipeline::from_config(sandbox.root(), &config.hooks, redactor);
        let dirs = exec::search_dirs(search_path, sandbox.root());
        let programs = exec::resolve_programs(&config.allow.exec, &dirs, sandbox.root());
        let helper = std::env::current_exe().unwrap_or_default();
        let root = sandbox.root().to_owned();
        Ok(Self {
            sandbox,
            pipeline,
            limit: FileLimit { kb: config.budget.max_file_kb },
            programs,
            spill: SpillBudget::new(DEFAULT_SPILL_BUDGET),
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

    /// Set when programs may run but the sandbox is switched off (`[sandbox] backend = "off"`).
    /// The caller should show it to the user.
    pub fn sandbox_warning(&self) -> Option<String> {
        (self.exec_allowed && self.confinement.is_off()).then(|| {
            "the OS sandbox is off ([sandbox] backend = \"off\"): programs started by exec can read and \
             write whatever you can, use the network and outlive the call"
                .to_owned()
        })
    }

    /// Replaces the disk budget for spilled `exec` output (default 256 MiB for the whole task).
    #[must_use]
    pub fn with_spill_budget(mut self, bytes: u64) -> Self {
        self.spill = SpillBudget::new(bytes);
        self
    }

    /// Why the audit log is off for this run, if it is. The caller can report it once.
    pub fn audit_error(&self) -> Option<String> {
        self.pipeline.audit_error()
    }

    /// Script output uses the same task directory as host output.
    pub fn spills(&self) -> &TaskSpills {
        self.pipeline.spills()
    }
}

impl Host for ToolHost {
    fn functions(&self) -> Vec<String> {
        FUNCTIONS.iter().map(|f| (*f).to_owned()).collect()
    }

    fn call(&self, function: &str, args: Value, ctx: &CallContext<'_>) -> Result<Value, HostError> {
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
        let call = |spec: &Spec, truncate| Call { function, log_args: args::log_args(spec, &args), truncate };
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
                    spill: &self.spill,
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
            other => Err(HostError::new(format!(
                "unknown host function `{other}`. Available: {}",
                FUNCTIONS.join(", ")
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declarations_name_every_host_function() {
        let dir = tempfile::tempdir().unwrap();
        let host = ToolHost::new(dir.path().to_path_buf(), &Config::default(), Redactor::default()).unwrap();
        for name in host.functions() {
            let method = name.rsplit('.').next().unwrap_or(&name);
            assert!(DECLARATIONS.contains(&format!("{method}(args")), "{name} is not declared");
            if let Some((object, _)) = name.split_once('.') {
                assert!(DECLARATIONS.contains(&format!("{object}: {{")), "{object} is not declared");
            }
        }
    }
}
