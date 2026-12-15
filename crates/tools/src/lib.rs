//! Host functions the model's scripts can call: `fs.read`, `fs.write`, `fs.remove`,
//! `fs.rename`, `fs.list` and `exec`, each behind the [`ader_hooks::Pipeline`].
//!
//! A function returns complete data or a typed error; partial data only when the script asked
//! for a part, and then marked in a field. There is no OS sandbox yet: an allowed program
//! can do anything the user can.

mod args;
mod exec;
mod fs;
mod gitconfig;
mod lock;
mod paths;

use std::ffi::OsStr;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use ader_config::Config;
use ader_engine::{CallContext, Host, HostError};
use ader_hooks::{Call, Pipeline, Redactor, TaskSpills, TruncateField};
use serde_json::Value;

use crate::args::Spec;
use crate::exec::{ExecEnv, Program, SpillBudget, DEFAULT_SPILL_BUDGET};
use crate::fs::FileLimit;
use crate::paths::Sandbox;

pub use crate::lock::{ExclusiveGuard, LockError, ProjectLock, SharedGuard};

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
    spill: Arc<SpillBudget>,
    lock: Arc<ProjectLock>,
    /// Runs after the budget step of every call, to hold a call there in tests.
    #[cfg(test)]
    after_budget: std::sync::Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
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
        let mut pipeline = Pipeline::from_config(sandbox.root(), &config.hooks, redactor);
        let spill = Arc::new(SpillBudget::new(DEFAULT_SPILL_BUDGET));
        pipeline.set_spill_charge(spill.clone());
        let programs = exec::resolve_programs(&config.allow.exec, search_path, sandbox.root());
        Ok(Self {
            sandbox,
            pipeline,
            limit: FileLimit { kb: config.budget.max_file_kb },
            programs,
            spill,
            lock: ProjectLock::for_root(&project_root),
            #[cfg(test)]
            after_budget: std::sync::Mutex::new(None),
        })
    }

    /// Replaces the disk budget for spilled `exec` output (default 256 MiB for the whole task).
    #[must_use]
    pub fn with_spill_budget(mut self, bytes: u64) -> Self {
        self.spill = Arc::new(SpillBudget::new(bytes));
        self.pipeline.set_spill_charge(self.spill.clone());
        self
    }

    /// The lock every host call holds from its policy check to its end: exclusive for
    /// `fs.write`, `fs.remove`, `fs.rename` and `exec`, shared for `fs.read` and `fs.list`. Code
    /// that stages files for `exec` takes it the same way.
    pub fn project_lock(&self) -> &ProjectLock {
        &self.lock
    }

    /// Runs `run` holding the project lock in the mode `function` needs; gives up when the
    /// deadline passes or the task is cancelled while waiting. An unknown function takes no lock.
    fn locked(
        &self,
        function: &str,
        ctx: &CallContext<'_>,
        run: impl FnOnce() -> Result<Value, HostError>,
    ) -> Result<Value, HostError> {
        // Only held for their `Drop`.
        let waited = match function {
            "fs.read" | "fs.list" => {
                self.lock.shared_until_or(ctx.deadline, ctx.cancel, ctx.stop).map(|g| (Some(g), None))
            }
            "fs.write" | "fs.remove" | "fs.rename" | "exec" => {
                self.lock.exclusive_until_or(ctx.deadline, ctx.cancel, ctx.stop).map(|g| (None, Some(g)))
            }
            _ => Ok((None, None)),
        };
        let _held = waited.map_err(|why| refusal(function, why))?;
        // The wait may have used up the time: a body must not start after the deadline or a cancel.
        if let Some(why) = lock_refusal(ctx) {
            return Err(refusal(function, why));
        }
        run()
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

fn lock_refusal(ctx: &CallContext<'_>) -> Option<LockError> {
    if ctx.is_cancelled() {
        Some(LockError::Cancelled)
    } else if Instant::now() >= ctx.deadline {
        Some(LockError::Deadline)
    } else {
        None
    }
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
        FUNCTIONS.iter().map(|f| (*f).to_owned()).collect()
    }

    fn call(&self, function: &str, args: Value, ctx: &CallContext<'_>) -> Result<Value, HostError> {
        self.locked(function, ctx, || self.dispatch(function, args, ctx))
    }
}

impl ToolHost {
    /// The pipeline, with a last look at cancel and deadline between the budget and the body: the
    /// body is the side effect, and policy or budget may have taken long enough for either to
    /// have come.
    fn run<P>(
        &self,
        ctx: &CallContext<'_>,
        function: &str,
        call: &Call<'_>,
        policy: impl FnOnce() -> Result<P, HostError>,
        budget: impl FnOnce(&P) -> Result<(), HostError>,
        body: impl FnOnce(P) -> Result<Value, HostError>,
    ) -> Result<Value, HostError> {
        self.pipeline.run(
            call,
            policy,
            |p| {
                budget(p)?;
                #[cfg(test)]
                if let Some(hook) = &*self.after_budget.lock().unwrap_or_else(|e| e.into_inner()) {
                    hook();
                }
                Ok(())
            },
            |p| {
                if let Some(why) = lock_refusal(ctx) {
                    let why = match why {
                        LockError::Deadline => "the time limit passed before it could act",
                        LockError::Cancelled => "the task was cancelled before it could act",
                    };
                    return Err(HostError::new(format!("`{function}` was not started: {why}")));
                }
                body(p)
            },
        )
    }

    fn dispatch(&self, function: &str, args: Value, ctx: &CallContext<'_>) -> Result<Value, HostError> {
        let sb = &self.sandbox;
        let limit = self.limit;
        let call = |spec: &Spec, truncate| Call { function, log_args: args::log_args(spec, &args), truncate };
        match function {
            "fs.read" => self.run(
                ctx,
                function,
                &call(&fs::READ, &[]),
                || fs::read_policy(sb, &args),
                |r| fs::read_budget(limit, r),
                |r| fs::read_body(limit, self.pipeline.redactor(), r),
            ),
            "fs.write" => self.run(
                ctx,
                function,
                &call(&fs::WRITE, &[]),
                || fs::write_policy(sb, &args),
                |r| fs::write_budget(limit, r),
                fs::write_body,
            ),
            "fs.remove" => self.run(
                ctx,
                function,
                &call(&fs::REMOVE, &[]),
                || fs::remove_policy(sb, &args),
                |_| Ok(()),
                fs::remove_body,
            ),
            "fs.rename" => self.run(
                ctx,
                function,
                &call(&fs::RENAME, &[]),
                || fs::rename_policy(sb, &args),
                |_| Ok(()),
                fs::rename_body,
            ),
            "fs.list" => self.run(
                ctx,
                function,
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
                self.run(
                    ctx,
                    function,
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
        let resumed = std::sync::Mutex::new(resumed);
        let (go, going) = mpsc::channel::<()>();
        let going = std::sync::Mutex::new(going);
        let (renamed, rename_done) = mpsc::channel::<()>();
        let write_args = json!({"path": "live/data/note", "content": "note"});

        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                host.locked("fs.write", &ctx, || {
                    host.pipeline.run(
                        &Call { function: "fs.write", log_args: json!({}), truncate: &[] },
                        || fs::write_policy(&host.sandbox, &write_args),
                        |r| {
                            fs::write_budget(host.limit, r)?;
                            paused.send(()).unwrap();
                            resumed.lock().unwrap().recv_timeout(Duration::from_secs(10)).unwrap();
                            Ok(())
                        },
                        |r| {
                            // The policy must still hold when the body runs.
                            fs::write_policy(&host.sandbox, &write_args)?;
                            fs::write_body(r)
                        },
                    )
                })
            });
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
            let near = Instant::now() + Duration::from_millis(200);
            let deadline = if cancel_comes { Instant::now() + Duration::from_secs(60) } else { near };
            let flag = cancel.clone();
            *host.after_budget.lock().unwrap() = Some(Box::new(move || {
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
            assert!(error.message.contains("was not started"), "{error:?}");
            assert!(!dir.path().join("out.txt").exists(), "cancel_comes={cancel_comes}");
        }
    }

    #[test]
    fn two_hosts_on_one_root_exclude_each_other() {
        use std::sync::atomic::AtomicBool;
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let first = ToolHost::new(dir.path().to_path_buf(), &Config::default(), Redactor::default()).unwrap();
        let second =
            ToolHost::new(dir.path().to_path_buf(), &Config::default(), Redactor::default()).unwrap();
        let cancel = AtomicBool::new(false);
        let ctx = CallContext::new(Instant::now() + Duration::from_millis(50), &cancel);
        let _held = first.project_lock().exclusive();
        let error = second.call("fs.list", json!({"path": "."}), &ctx).unwrap_err();
        assert!(error.message.contains("was not started"), "{error:?}");
    }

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
