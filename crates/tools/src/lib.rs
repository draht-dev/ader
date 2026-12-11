//! Host functions the model's scripts can call: `fs.read`, `fs.write`, `fs.remove`,
//! `fs.rename`, `fs.list` and `exec`, each behind the [`ader_hooks::Pipeline`].
//!
//! A function returns complete data or a typed error; partial data only when the script asked
//! for a part, and then marked in a field. There is no OS sandbox yet: an allowed program
//! can do anything the user can.

mod args;
mod discovery;
mod exec;
mod fs;
mod gitconfig;
mod paths;
mod schema;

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
use crate::paths::Sandbox;

pub use discovery::declarations;
pub use schema::schema_to_type;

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
}

impl ToolHost {
    /// Fails when `project_root` cannot be resolved or an `allow` path cannot be resolved.
    /// `allow.exec` names are resolved against this process's `PATH` now, once.
    pub fn new(project_root: PathBuf, config: &Config, redactor: Redactor) -> io::Result<Self> {
        let search_path = std::env::var_os("PATH").unwrap_or_default();
        Self::with_search_path(project_root, config, redactor, &search_path)
    }

    /// Like [`ToolHost::new`] with an explicit PATH value. Entries that are empty, relative or
    /// inside the project are ignored, so a script cannot plant a program there and have it run.
    pub fn with_search_path(
        project_root: PathBuf,
        config: &Config,
        redactor: Redactor,
        search_path: &OsStr,
    ) -> io::Result<Self> {
        let sandbox = Sandbox::new(&project_root, &config.allow)?;
        let pipeline = Pipeline::from_config(sandbox.root(), &config.hooks, redactor);
        let programs = exec::resolve_programs(&config.allow.exec, search_path, sandbox.root());
        Ok(Self {
            sandbox,
            pipeline,
            limit: FileLimit { kb: config.budget.max_file_kb },
            programs,
            spill: SpillBudget::new(DEFAULT_SPILL_BUDGET),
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
        let limit = self.limit;
        let call = |spec: &Spec, truncate| Call { function, log_args: args::log_args(spec, &args), truncate };
        match function {
            // A discovery global, not another callable under `tools` or a provider tool.
            "api" => self.pipeline.run(
                &Call { function, log_args: Value::Null, truncate: &[] },
                || Ok(()),
                |_| Ok(()),
                |()| discovery::discover(&args),
            ),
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
                };
                self.pipeline.run(
                    &call(&exec::EXEC, &EXEC_TRUNCATE),
                    || exec::policy(sb, &self.programs, &args),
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
        let text = declarations(Config::default().budget.declaration_tokens);
        for name in host.functions() {
            let method = name.rsplit('.').next().unwrap_or(&name);
            assert!(text.contains(&format!("{method}(args")), "{name} is not declared");
            if let Some((object, _)) = name.split_once('.') {
                assert!(text.contains(&format!("{object}: {{")), "{object} is not declared");
            }
        }
    }
}
