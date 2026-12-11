//! Host functions the model's scripts can call: `fs.read`, `fs.write`, `fs.remove`,
//! `fs.rename`, `fs.list` and `exec`, each behind the [`ader_hooks::Pipeline`].
//!
//! A function returns complete data or a typed error; partial data only when the script asked
//! for a part, and then marked in a field. There is no OS sandbox yet: an allowed program
//! can do anything the user can.

mod args;
mod exec;
mod fs;
mod paths;

use std::io;
use std::path::PathBuf;

use ader_config::Config;
use ader_engine::{CallContext, Host, HostError};
use ader_hooks::{Call, Pipeline, Redactor, TruncateField};
use serde_json::Value;

use crate::fs::FileLimit;
use crate::paths::Sandbox;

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
    allow_exec: Vec<String>,
}

impl ToolHost {
    /// Fails when `project_root` cannot be resolved or an `allow` path cannot be resolved.
    pub fn new(project_root: PathBuf, config: &Config, redactor: Redactor) -> io::Result<Self> {
        let sandbox = Sandbox::new(&project_root, &config.allow)?;
        let pipeline = Pipeline::from_config(sandbox.root(), &config.hooks, redactor);
        Ok(Self {
            sandbox,
            pipeline,
            limit: FileLimit { kb: config.budget.max_file_kb },
            allow_exec: config.allow.exec.clone(),
        })
    }
}

impl Host for ToolHost {
    fn functions(&self) -> Vec<String> {
        FUNCTIONS.iter().map(|f| (*f).to_owned()).collect()
    }

    fn call(&self, function: &str, args: Value, _ctx: &CallContext<'_>) -> Result<Value, HostError> {
        let sb = &self.sandbox;
        let limit = self.limit;
        let call = |truncate| Call { function, log_args: args::log_args(&args), truncate };
        match function {
            "fs.read" => self.pipeline.run(
                &call(&[]),
                || fs::read_policy(sb, &args),
                |r| fs::read_budget(limit, r),
                |r| fs::read_body(limit, r),
            ),
            "fs.write" => self.pipeline.run(
                &call(&[]),
                || fs::write_policy(sb, &args),
                |r| fs::write_budget(limit, r),
                fs::write_body,
            ),
            "fs.remove" => {
                self.pipeline.run(&call(&[]), || fs::remove_policy(sb, &args), |_| Ok(()), fs::remove_body)
            }
            "fs.rename" => {
                self.pipeline.run(&call(&[]), || fs::rename_policy(sb, &args), |_| Ok(()), fs::rename_body)
            }
            "fs.list" => self.pipeline.run(
                &call(&[]),
                || fs::list_policy(sb, &args),
                |_| Ok(()),
                |r| fs::list_body(sb, r),
            ),
            "exec" => self.pipeline.run(
                &call(&EXEC_TRUNCATE),
                || exec::policy(sb, &self.allow_exec, &args),
                |_| Ok(()),
                exec::body,
            ),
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
