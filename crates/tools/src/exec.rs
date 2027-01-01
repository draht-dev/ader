//! `exec`: run an allowed program without a shell.

use std::cell::{Cell, RefCell};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{BorrowedFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use ader_engine::{CallContext, HostError};
use ader_hooks::{
    is_private_env_name, ByteMasker, Meter, Redactor, Reservation, SpillBudget, TaskSpills, Violation,
    ViolationKind,
};
use ader_sandbox::Backend;
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
use rustix::process::{kill_process, kill_process_group, waitid, Pid, Signal, WaitId, WaitIdOptions};
use serde_json::{json, Map, Value};

use crate::args::{Args, Spec};
use crate::deny::{Deny, Hidden};
use crate::fs::check_alive;
use crate::net::{Net, Record};
use crate::net_proxy::ExecNet;
use crate::offline;
use crate::outer_repository;
use crate::ownership;
use crate::paths::Sandbox;
use crate::sandbox::{self, Chosen, Job, Run, SandboxRuntime};
use crate::stage::Stop;

const DEFAULT_TIMEOUT_S: u64 = 120;
const MAX_TIMEOUT_S: u64 = 600;
/// How long to wait for the pipes after the child is gone. A process that left its group
/// can keep them open; its output is then cut at this point.
const PIPE_GRACE: Duration = Duration::from_secs(2);
/// Per stream, whatever `hooks.truncate_kb` says: past this the program is killed.
const HARD_CAP_BYTES: u64 = 64 << 20;
const POLL_INTERVAL: Duration = Duration::from_millis(20);

pub const EXEC: Spec = Spec {
    function: "exec",
    shape: "{ cmd: string, args?: string[], cwd?: string, stdin?: string, timeout_s?: number }",
    known: &["cmd", "args", "cwd", "stdin", "timeout_s"],
};

/// An `allow.exec` name and the absolute program it resolves to, if PATH has one.
#[derive(Debug, Clone)]
pub struct Program {
    pub name: String,
    pub path: Option<PathBuf>,
}

/// The entries of `search_path` that programs may be taken from: skips those that are empty,
/// relative or inside the project (after canonicalization), so a script cannot get its own file
/// run by planting it where PATH looks.
pub fn search_dirs(search_path: &OsStr, project_root: &Path) -> Vec<PathBuf> {
    std::env::split_paths(search_path)
        .filter(|d| d.is_absolute())
        .filter_map(|d| d.canonicalize().ok())
        .filter(|d| !d.starts_with(project_root))
        .collect()
}

/// Resolves each name once against `dirs` (see [`search_dirs`]).
pub fn resolve_programs(names: &[String], dirs: &[PathBuf], project_root: &Path) -> Vec<Program> {
    let find = |name: &str| {
        dirs.iter().map(|d| d.join(name)).find(|candidate| {
            let executable =
                fs::metadata(candidate).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
            // A link in a system directory must not lead back into the project either.
            executable && candidate.canonicalize().is_ok_and(|real| !real.starts_with(project_root))
        })
    };
    names.iter().map(|name| Program { name: name.clone(), path: find(name) }).collect()
}

pub struct ExecReq {
    pub cmd: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    cwd: PathBuf,
    stdin: Option<String>,
    timeout: Duration,
    /// `None` when `[sandbox] backend = "off"`.
    pub confinement: Option<Chosen>,
}

pub fn policy(
    sb: &Sandbox,
    programs: &[Program],
    rt: &SandboxRuntime,
    args: &Value,
) -> Result<ExecReq, HostError> {
    let a = Args::parse(&EXEC, args)?;
    let cmd = a.string("cmd")?;
    let cmd_args = a.opt_string_list("args")?.unwrap_or_default();
    let cwd_raw = a.opt_string("cwd")?.unwrap_or_else(|| ".".into());
    let stdin = a.opt_string("stdin")?;
    let timeout_s = a.opt_u64("timeout_s")?.unwrap_or(DEFAULT_TIMEOUT_S);
    if !(1..=MAX_TIMEOUT_S).contains(&timeout_s) {
        return Err(a.error(format!("`timeout_s` must be between 1 and {MAX_TIMEOUT_S}")));
    }

    let Some(program) = programs.iter().find(|p| p.name == cmd) else {
        let hint = if programs.is_empty() {
            "No programs are allowed. Add program names to `exec` under [allow] in ader.toml to enable them."
                .to_string()
        } else {
            format!(
                "Allowed programs: {}. Pass a bare program name from this list.",
                programs.iter().map(|p| format!("`{}`", p.name)).collect::<Vec<_>>().join(", ")
            )
        };
        return Err(Violation {
            kind: ViolationKind::Policy,
            rule: "allow.exec".into(),
            limit: None,
            used: None,
            message: format!("program `{cmd}` is not in allow.exec"),
            hint,
        }
        .into());
    };
    let path = program.path.clone().ok_or_else(|| not_found(&cmd))?;

    let cwd = sb.resolve(&cwd_raw, true)?;
    if !cwd.starts_with(sb.root()) {
        return Err(Violation {
            kind: ViolationKind::Policy,
            rule: "cwd".into(),
            limit: None,
            used: None,
            message: format!("cwd `{cwd_raw}` is outside the project"),
            hint: "Use a directory inside the project; paths are relative to the project root.".into(),
        }
        .into());
    }
    if !cwd.is_dir() {
        return Err(a.error(format!("`cwd` `{cwd_raw}` is not a directory")));
    }
    // Last, so that a request that is refused for another reason does not run the backend check.
    let confinement = rt.choose(sb)?;
    Ok(ExecReq {
        cmd,
        program: path,
        args: cmd_args,
        cwd,
        stdin,
        timeout: Duration::from_secs(timeout_s),
        confinement,
    })
}

/// A request for a program that runs outside the sandbox in `cwd`, whatever `[sandbox]` says.
pub fn outside(program: &Program, args: Vec<String>, cwd: PathBuf) -> Result<ExecReq, HostError> {
    Ok(ExecReq {
        cmd: program.name.clone(),
        program: program.path.clone().ok_or_else(|| not_found(&program.name))?,
        args,
        cwd,
        stdin: None,
        timeout: Duration::from_secs(DEFAULT_TIMEOUT_S),
        confinement: None,
    })
}

fn not_found(cmd: &str) -> HostError {
    HostError::new(format!(
        "exec: `{cmd}` was not found on PATH (project-local, relative and empty PATH entries are ignored)"
    ))
}

/// Holds one program start.
pub fn budget<'m>(task: &'m Meter, req: &ExecReq) -> Result<Reservation<'m>, HostError> {
    task.reserve(1).map_err(|full| {
        full.violation(
            format!("`{}` was not started: the task may start {} programs", req.cmd, full.limit),
            "No more programs can be started in this task. Finish with what you have and say what is still to be \
             run."
                .into(),
        )
        .into()
    })
}

/// The process that runs `req`, with `extra` added to the environment. A sandboxed program is run by
/// `helper supervise <job>`, which sandboxes it and kills what it leaves behind; the job files live as
/// long as the job. Without a sandbox the program gets ader's environment minus what looks like a secret,
/// and a helper, if there is one, becomes it in a session of its own. Either way the process is, or makes
/// itself, the leader of a process group.
///
/// `proxy`: the caller takes the job's handoff and runs the proxy to the hosts of `allow.net`. Without it
/// a sandboxed program has no network, whatever is listed there. `git`: it may commit, if the user allows that.
/// `hidden`: what a sandboxed program must not see.
#[allow(clippy::too_many_arguments)]
pub fn command_for(
    req: &ExecReq,
    sb: &Sandbox,
    sandbox: &SandboxRuntime,
    extra: &[(String, String)],
    proxy: bool,
    git: bool,
    hidden: &Hidden,
) -> Result<(Command, Option<Job>), HostError> {
    let Some(available) = &req.confinement else {
        let mut command = match sandbox.starter() {
            Some(helper) => ader_sandbox::own_session(helper, &req.program, &req.cmd),
            None => {
                let mut command = Command::new(&req.program);
                command.arg0(&req.cmd).process_group(0);
                command
            }
        };
        command.args(&req.args).current_dir(&req.cwd);
        // Lossy: a name that is not UTF-8 (`OPENAI_\xff`) keeps its prefix and is still removed.
        for (name, _) in std::env::vars_os() {
            if is_private_env_name(&name.to_string_lossy()) {
                command.env_remove(name);
            }
        }
        let listed = sandbox.toolchains.env().iter().chain(extra);
        command.envs(listed.map(|(name, value)| (name, value)));
        return Ok((command, None));
    };
    let run = Run {
        program: &req.program,
        argv0: &req.cmd,
        args: &req.args,
        cwd: &req.cwd,
        env: extra,
        proxy,
        git,
        hidden,
    };
    let mut job = sandbox.prepare(sb, available, &run)?;
    Ok((job.command(), Some(job)))
}

/// What the body needs from the host besides the request.
pub struct ExecEnv<'a> {
    pub files: &'a TaskSpills,
    pub redactor: &'a Redactor,
    /// `hooks.truncate_kb` in bytes.
    pub truncate_bytes: usize,
    pub spill: &'a SpillBudget,
    pub sb: &'a Sandbox,
    pub sandbox: &'a SandboxRuntime,
    pub deny: &'a Deny,
    pub net: &'a Net,
    /// Takes every connection the program makes.
    pub record: &'a dyn Fn(Record),
    /// Set when the call may have changed the project.
    pub changed: &'a Cell<bool>,
    /// More for the audit log.
    pub noted: &'a RefCell<Map<String, Value>>,
}

/// Runs the program on this thread: one poll loop feeds stdin and drains both pipes. Only
/// the wait for an empty supervisor can outlive the call. Ends at exit, at the earlier of `timeout_s` and
/// `ctx.deadline` (the group is killed, `timed_out: true`), when a stream hits the hard cap or
/// the task's spill budget is used up (killed, `output_cap_hit: true`) or when `ctx.is_cancelled()` is
/// set (killed, an error). Every kill also kills the child by pid: a program that left its
/// process group is out of the group's reach. `held` is charged once a process was started, also
/// when the sandbox then reports that it could not start the program: a program can print the same.
pub fn body(
    req: ExecReq,
    env: &ExecEnv<'_>,
    ctx: &CallContext<'_>,
    mut held: Reservation<'_>,
) -> Result<Value, HostError> {
    let start = Instant::now();
    let command_deadline = start + req.timeout;
    let deadline = command_deadline.min(ctx.deadline);
    if start >= deadline {
        return Err(HostError::new("exec: the script's time limit is already over"));
    }
    let late = Cell::new(false);
    let hidden = match req.confinement {
        Some(_) => env.deny.hidden(env.sb, &|| {
            check_alive("exec", ctx)?;
            late.set(Instant::now() >= command_deadline);
            if late.get() {
                Err(HostError::new("exec: `timeout_s` is over"))
            } else {
                Ok(())
            }
        }),
        None => Ok(Hidden::default()),
    };
    let hidden = match hidden {
        Err(_) if late.get() => {
            return Ok(json!({
                "code": null,
                "stdout": "",
                "stderr": "",
                "timed_out": true,
                "truncated": false,
                "sandbox_hint": "The program was not started: `timeout_s` was over before ader had looked for denied files.",
            }))
        }
        hidden => hidden?,
    };
    let (mut command, mut job) = command_for(&req, env.sb, env.sandbox, &[], true, true, &hidden)?;
    // Ends with the call, however that ends.
    let mut network =
        job.as_mut().and_then(|job| job.take_handoff()).map(|h| ExecNet::new(h, env.net, env.record));
    command
        .stdin(if req.stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let sandboxed = job.as_ref();
    let mut child =
        command.spawn().map_err(|e| HostError::new(format!("exec: cannot start `{}`: {e}", req.cmd)))?;
    held.spend(1);
    // Without staging every start may.
    env.changed.set(job.as_ref().is_none_or(Job::changed_project));
    env.sandbox.started(req.confinement.as_ref());

    let setup = |what: &str, e: io::Error| HostError::new(format!("exec: cannot set up {what}: {e}"));
    let mut stdin = match (req.stdin, child.stdin.take()) {
        (Some(text), Some(pipe)) => {
            Some((nonblocking(pipe.into()).map_err(|e| setup("stdin", e))?, text.into_bytes(), 0usize))
        }
        _ => None,
    };
    let open = |pipe: Option<OwnedFd>| pipe.map(nonblocking).transpose();
    let mut out =
        Stream::new(open(child.stdout.take().map(Into::into)).map_err(|e| setup("stdout", e))?, env);
    let mut err =
        Stream::new(open(child.stderr.take().map(Into::into)).map_err(|e| setup("stderr", e))?, env);

    let pid = i32::try_from(child.id()).ok().and_then(Pid::from_raw);
    let mut ended: Option<Instant> = None;
    let mut reaped = None;
    let mut timed_out = false;
    loop {
        if ctx.is_cancelled() {
            network.iter().for_each(ExecNet::cut);
            kill_all(&mut child, pid, sandboxed);
            let _ = reap(&mut child, pid, sandboxed);
            return Err(HostError::new("exec: cancelled; the program was killed"));
        }
        let now = Instant::now();
        if ended.is_none() {
            if exited(&mut child, pid) {
                // The program is gone but not yet reaped, so its group id cannot be reused:
                // kill what it left behind, such as a background process holding the pipes.
                kill_all(&mut child, pid, None);
                ended = Some(now);
            } else if now >= deadline {
                network.iter().for_each(ExecNet::cut);
                kill_all(&mut child, pid, sandboxed);
                timed_out = true;
                ended = Some(now);
            } else if out.cap_hit || err.cap_hit {
                network.iter().for_each(ExecNet::cut);
                kill_all(&mut child, pid, sandboxed);
                ended = Some(now);
            } else if out.pipe.is_none() && err.pipe.is_none() {
                reaped = reap_later(pid, sandboxed);
                if reaped.is_some() {
                    break;
                }
            }
        }
        if let Some(at) = ended {
            if (out.pipe.is_none() && err.pipe.is_none()) || now.duration_since(at) >= PIPE_GRACE {
                break;
            }
        }

        let wait = POLL_INTERVAL.min(deadline.saturating_duration_since(now)).max(Duration::from_millis(1));
        let handoff = network.as_ref().and_then(ExecNet::waits_for);
        wait_for_io(&out, &err, stdin.as_ref().map(|(f, _, _)| f), handoff, wait);
        if let Some(Err(e)) = network.as_mut().map(ExecNet::step) {
            kill_all(&mut child, pid, sandboxed);
            let _ = reap(&mut child, pid, sandboxed);
            return Err(HostError::new(format!("exec: cannot start the network proxy: {e}")));
        }
        let mut io_failed = |e: io::Error| {
            kill_all(&mut child, pid, sandboxed);
            let _ = reap(&mut child, pid, sandboxed);
            HostError::new(format!("exec: cannot save the program's output: {e}"))
        };
        out.drain(env.spill).map_err(&mut io_failed)?;
        err.drain(env.spill).map_err(&mut io_failed)?;
        if let Some((pipe, bytes, sent)) = &mut stdin {
            if feed(pipe, bytes, sent) {
                stdin = None;
            }
        }
    }
    drop(stdin);
    let status = match reaped {
        Some(status) => status,
        None => wait_for_exit(&mut child, pid, ctx, &mut timed_out, sandboxed)?,
    };
    let net_refused = network.map(ExecNet::finish).unwrap_or_default();
    if let Some(job) = &job {
        // The supervisor's own account of a failed cleanup, kept apart from the program's stderr.
        if let Some(why) = job.supervisor_report() {
            return Err(HostError::new(format!(
                "exec: the sandbox reported a failure for `{}`: {why}",
                req.cmd
            )));
        }
        if let Some(why) = sandbox::setup_failure(status.code(), &err.head) {
            let backend = req.confinement.as_ref().map(|chosen| chosen.backend);
            let cause = env.sandbox.toolchains.out_of_reach(env.sb, backend, &req.program);
            let cause = cause.map_or(String::new(), |cause| format!("; {cause}"));
            return Err(HostError::new(format!(
                "exec: the sandbox could not start `{}`: {why}{cause}",
                req.cmd
            )));
        }
    } else if env.sandbox.starter().is_some() {
        if let Some(why) = sandbox::setup_failure(status.code(), &err.head) {
            return Err(HostError::new(format!("exec: cannot start `{}`: {why}", req.cmd)));
        }
    }
    // What a program that ader stopped would give says nothing about the program.
    let stopped = timed_out || out.cap_hit || err.cap_hit;
    let code = status.code().or_else(|| status.signal().map(|signal| 128 + signal)).filter(|_| !stopped);
    let mut outcome = sandbox::Outcome::default();
    if let Some(job) = &mut job {
        let alive = || {
            // Looked at while the changes are validated and prepared, never during the commit.
            if ctx.is_cancelled() {
                Err(Stop::Cancelled)
            } else if Instant::now() >= ctx.deadline {
                Err(Stop::ScriptDeadline)
            } else if Instant::now() >= command_deadline {
                Err(Stop::CommandTimeout)
            } else {
                Ok(())
            }
        };
        let finished = job.finish(!stopped, code, &err.head, &alive);
        env.changed.set(job.changed_project());
        outcome = finished?;
        timed_out |= outcome.timed_out;
        if !outcome.refs.is_empty() {
            let refs: Vec<_> = outcome.refs.iter().map(|moved| moved.masked(env.redactor)).collect();
            env.noted.borrow_mut().insert("git_refs".into(), refs.into());
        }
        if status.code() != Some(0) {
            let (output, toolchains) = ([&out.head[..], &err.head], &env.sandbox.toolchains);
            let mut hints: Vec<String> = outcome.hint.take().into_iter().collect();
            let native = req.confinement.as_ref().is_some_and(|chosen| chosen.backend == Backend::Landlock);
            hints.extend(offline::hint(output, native, env.sandbox.has_proxy()));
            hints.extend(ownership::hint(output).filter(|_| !native));
            if !timed_out {
                hints.extend(toolchains.missing_cache(env.sb, &req.cmd, output));
                if let Some(hint) = outer_repository::hint(env.sb, toolchains, &err.head) {
                    hints.push(hint);
                    hints.extend(job.no_commit_hint());
                }
            }
            outcome.hint = (!hints.is_empty()).then(|| hints.join(" "));
        }
    }

    out.seal()
        .and_then(|()| err.seal())
        .map_err(|e| HostError::new(format!("exec: cannot save the program's output: {e}")))?;
    let mut result = Map::new();
    result.insert("code".into(), json!(code.filter(|_| !timed_out)));
    let (stdout, out_cut) = out.finish(env, "", &mut result);
    let (stderr, err_cut) = err.finish(env, "stderr_", &mut result);
    result.insert("stdout".into(), stdout.into());
    result.insert("stderr".into(), stderr.into());
    result.insert("timed_out".into(), timed_out.into());
    let truncated = out_cut || err_cut;
    result.insert("truncated".into(), truncated.into());
    if out.cap_hit || err.cap_hit {
        result.insert("output_cap_hit".into(), true.into());
    }
    if outcome.applied > 0 {
        result.insert("applied_changes".into(), outcome.applied.into());
    }
    if outcome.discarded > 0 {
        result.insert("discarded_changes".into(), outcome.discarded.into());
    }
    if !net_refused.is_empty() {
        result.insert("net_refused".into(), net_refused.into());
    }
    if let Some(hint) = [outcome.conflict, outcome.hint].into_iter().flatten().reduce(|a, b| a + " " + &b) {
        result.insert("sandbox_hint".into(), hint.into());
    }
    Ok(Value::Object(result))
}

/// A report proves the whole program is gone, even after SIGTERM. Hand off this supervisor
/// only at the final wait, when the caller can no longer signal its pid or process group.
fn reap_later(pid: Option<Pid>, job: Option<&sandbox::Job>) -> Option<ExitStatus> {
    use rustix::process::{waitpid, WaitOptions};
    let pid = pid?;
    let code = job?.reaped_code()?;
    std::thread::Builder::new()
        .name("overlay-reap".into())
        .spawn(move || while let Err(rustix::io::Errno::INTR) = waitpid(Some(pid), WaitOptions::empty()) {})
        .ok()?;
    Some(ExitStatus::from_raw(i32::from(code) << 8))
}

/// How long the sandbox supervisor gets to end the program's whole tree after SIGTERM: longer
/// than its own cleanup patience, so that it can report a failure instead of being killed.
const SUPERVISOR_GRACE: Duration = Duration::from_secs(12);

/// Ends the call. With a sandbox job the child is the supervisor, which
/// kills every descendant, even those that left the process group with `setsid`; it is asked
/// with SIGTERM first. Then, and without a supervisor at once, SIGKILL to the child itself and to
/// its process group (the group kill alone misses a child that moved to another group).
///
/// A helper makes that group with `setsid`, its first step. Killed before it, the helper has started
/// nothing and there is no group; no other process can have made one, because the child is not reaped
/// and so its pid is still taken. The child has to go first: the other way round it could take that
/// step, and start something, after the group kill found no group.
pub fn kill_all(child: &mut Child, pid: Option<Pid>, job: Option<&Job>) {
    if let (Some(job), Some(pid)) = (job, pid) {
        if job.reaped_code().is_some() {
            return;
        }
        let _ = kill_process(pid, Signal::TERM);
        let until = Instant::now() + SUPERVISOR_GRACE;
        while !exited(child, Some(pid)) && Instant::now() < until {
            if job.reaped_code().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    let _ = child.kill();
    if let Some(pid) = pid {
        let _ = kill_process_group(pid, Signal::KILL);
    }
}

/// Waits for a killed child, but not for good: a process stuck in the kernel must not hang the call.
pub fn reap(child: &mut Child, pid: Option<Pid>, job: Option<&Job>) -> Option<ExitStatus> {
    let until = Instant::now() + PIPE_GRACE;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < until => {
                if let Some(status) = reap_later(pid, job) {
                    return Some(status);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            _ => return None,
        }
    }
}

/// The final wait: polls, so that the script's deadline and a cancel are still honoured when
/// the child has not exited yet (a kill that did not reach it).
fn wait_for_exit(
    child: &mut Child,
    pid: Option<Pid>,
    ctx: &CallContext<'_>,
    timed_out: &mut bool,
    sandboxed: Option<&sandbox::Job>,
) -> Result<ExitStatus, HostError> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                if let Some(status) = reap_later(pid, sandboxed) {
                    return Ok(status);
                }
            }
            Err(e) => return Err(HostError::new(format!("exec: waiting for the program failed: {e}"))),
        }
        if ctx.is_cancelled() {
            kill_all(child, pid, sandboxed);
            let _ = reap(child, pid, sandboxed);
            return Err(HostError::new("exec: cancelled; the program was killed"));
        }
        if Instant::now() >= ctx.deadline {
            kill_all(child, pid, sandboxed);
            *timed_out = true;
            return reap(child, pid, sandboxed)
                .ok_or_else(|| HostError::new("exec: the program did not exit after it was killed"));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

pub fn nonblocking(fd: OwnedFd) -> io::Result<File> {
    fcntl_setfl(&fd, fcntl_getfl(&fd)? | OFlags::NONBLOCK)?;
    Ok(File::from(fd))
}

/// Whether the child has exited, without reaping it.
pub fn exited(child: &mut Child, pid: Option<Pid>) -> bool {
    match pid.map(|pid| {
        waitid(WaitId::Pid(pid), WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT)
    }) {
        Some(Ok(status)) => status.is_some(),
        _ => child.try_wait().ok().flatten().is_some(),
    }
}

fn wait_for_io(
    out: &Stream,
    err: &Stream,
    stdin: Option<&File>,
    handoff: Option<BorrowedFd<'_>>,
    timeout: Duration,
) {
    let mut fds = Vec::new();
    fds.extend(handoff.map(|fd| PollFd::from_borrowed_fd(fd, PollFlags::IN)));
    fds.extend(out.pipe.iter().map(|f| PollFd::new(f, PollFlags::IN)));
    fds.extend(err.pipe.iter().map(|f| PollFd::new(f, PollFlags::IN)));
    fds.extend(stdin.map(|f| PollFd::new(f, PollFlags::OUT)));
    let timeout = Timespec { tv_sec: 0, tv_nsec: i64::from(timeout.subsec_nanos()) };
    // An error (EINTR) just means the loop runs once more.
    let _ = poll(&mut fds, Some(&timeout));
}

/// Writes what the pipe takes. Returns true when stdin is done: all sent or the program is
/// not reading any more (not an error).
fn feed(pipe: &mut File, bytes: &[u8], sent: &mut usize) -> bool {
    while *sent < bytes.len() {
        match pipe.write(&bytes[*sent..]) {
            Ok(n) => *sent += n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return false,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return true,
        }
    }
    true
}

/// One output stream: the head in memory, everything past `truncate_bytes` in a spill file.
struct Stream<'a> {
    pipe: Option<File>,
    /// At most `truncate_bytes` plus the longest secret: the extra is look-ahead, so that
    /// redaction sees a secret that straddles the cut.
    head: Vec<u8>,
    head_cap: usize,
    cut_at: usize,
    total: u64,
    spill: Option<(File, String)>,
    /// Masks what goes to the spill file: the file never holds a secret, not even one that
    /// straddles two reads. The head stays raw in memory and is redacted when it is returned.
    mask: ByteMasker,
    /// Bytes of the task's spill budget this stream holds.
    reserved: u64,
    files: &'a TaskSpills,
    cap_hit: bool,
}

impl<'a> Stream<'a> {
    fn new(pipe: Option<File>, env: &ExecEnv<'a>) -> Self {
        Self {
            pipe,
            head: Vec::new(),
            head_cap: env.truncate_bytes.saturating_add(env.redactor.max_secret_len()),
            cut_at: env.truncate_bytes,
            total: 0,
            spill: None,
            mask: ByteMasker::new(env.redactor),
            reserved: 0,
            files: env.files,
            cap_hit: false,
        }
    }

    /// Reads what is available now; closes the stream at end of file, at the hard cap or when
    /// the task's spill budget is used up.
    fn drain(&mut self, budget: &SpillBudget) -> io::Result<()> {
        let mut chunk = [0u8; 64 * 1024];
        while let Some(pipe) = &mut self.pipe {
            match pipe.read(&mut chunk) {
                Ok(0) => self.pipe = None,
                Ok(n) => {
                    let room = usize::try_from(HARD_CAP_BYTES - self.total).unwrap_or(usize::MAX);
                    let fits = self.accept(&chunk[..n.min(room)], budget)?;
                    if !fits || n > room || self.total >= HARD_CAP_BYTES {
                        self.cap_hit = true;
                        self.pipe = None;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                // A broken pipe is the end of the stream.
                Err(_) => self.pipe = None,
            }
        }
        Ok(())
    }

    /// The output is over: writes what the mask still held back to the spill file.
    fn seal(&mut self) -> io::Result<()> {
        match &mut self.spill {
            Some((file, _)) => file.write_all(&self.mask.finish()),
            None => Ok(()),
        }
    }

    /// Keeps the chunk in the head and, past the cut, in the spill file. False when the spill
    /// budget has no room for it: the file is then deleted and the stream keeps only its head.
    fn accept(&mut self, chunk: &[u8], budget: &SpillBudget) -> io::Result<bool> {
        let new_total = self.total + chunk.len() as u64;
        let mut fits = true;
        if self.spill.is_none() && new_total > self.cut_at as u64 {
            // Everything before this chunk is still in the head, and goes into the file first.
            let need = self.head.len() as u64 + chunk.len() as u64;
            if budget.reserve(need) {
                self.reserved += need;
                let (mut file, path) = self.files.create_file()?;
                let mut masked = self.mask.push(&self.head);
                masked.extend(self.mask.push(chunk));
                file.write_all(&masked)?;
                self.spill = Some((file, path));
            } else {
                fits = false;
            }
        } else if let Some((file, _)) = &mut self.spill {
            if budget.reserve(chunk.len() as u64) {
                self.reserved += chunk.len() as u64;
                file.write_all(&self.mask.push(chunk))?;
            } else {
                fits = false;
            }
        }
        if !fits {
            // Space still held by a file that survives (undeletable, linked or moved) stays charged.
            let removed = self.spill.take().is_none_or(|(file, path)| self.files.remove_file(&path, &file));
            let held = std::mem::take(&mut self.reserved);
            if removed {
                budget.release(held);
            }
        }
        let keep = self.head_cap.saturating_sub(self.head.len()).min(chunk.len());
        self.head.extend_from_slice(&chunk[..keep]);
        self.total = new_total;
        Ok(fits)
    }

    /// The text to return, redacted and cut to `truncate_bytes`; adds `<prefix>omitted_bytes`
    /// and, when a spill file exists, `<prefix>full_output` (path relative to the project
    /// root); the flag says whether the output was cut.
    ///
    /// The cut is made in raw bytes, then the kept range is redacted with the bytes after the
    /// cut as context (as for a partial `fs.read`): a secret that straddles the cut is
    /// replaced, and earlier copies of it that shrink the text cannot move the cut.
    /// `omitted_bytes` counts the raw bytes past the cut.
    fn finish(&self, env: &ExecEnv<'_>, prefix: &str, result: &mut Map<String, Value>) -> (String, bool) {
        let cut_needed = self.total > self.cut_at as u64 || self.cap_hit;
        if !cut_needed {
            let text = env.redactor.redact_str(&String::from_utf8_lossy(&self.head)).into_owned();
            return (text, false);
        }
        let mut cut = self.cut_at.min(self.head.len());
        // Not inside a character: start from the byte that begins the one the cut would split.
        while cut > 0 && self.head.get(cut).is_some_and(|b| b & 0xC0 == 0x80) {
            cut -= 1;
        }
        let mut text = match env.redactor.redact_part(&self.head, 0..cut) {
            Some(redacted) => String::from_utf8_lossy(&redacted).into_owned(),
            None => String::from_utf8_lossy(&self.head[..cut]).into_owned(),
        };
        // A marker can be longer than the fragment it replaces. Cutting redacted text is safe.
        if text.len() > env.truncate_bytes {
            let mut end = env.truncate_bytes;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
        }
        result.insert(format!("{prefix}omitted_bytes"), self.total.saturating_sub(cut as u64).into());
        if let Some((_, path)) = &self.spill {
            result.insert(format!("{prefix}full_output"), path.clone().into());
        }
        (text, true)
    }
}
