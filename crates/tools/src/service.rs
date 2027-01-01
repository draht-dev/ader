//! Programs that stay up between host calls and talk over stdin and stdout, one line per message
//! (an MCP server). A [`Launcher`] starts them by the rules of `exec`: the program must be in
//! `allow.exec` unless the user's own file names it ([`ServiceProgram::global`]), no pattern of `hooks.deny`
//! may match its command line, every start counts for `budget.exec_max`, and it runs in the same OS sandbox
//! with the same environment. Only the network is another matter: there is no proxy for it, so in the sandbox
//! it has none.
//!
//! The user can take one out of the sandbox ([`ServiceProgram::sandbox`]). It then has the rights of the
//! user, so nothing below applies to it, and it must not start in the project: programs take code and settings
//! from the directory they start in.
//!
//! What such a program changes in the project is held to the rules of `exec` too, which are applied
//! when a program has ended. So [`Service::settle`], called after every exchange, ends the program
//! if it may have changed something and applies or refuses its changes; it is started again for the
//! next exchange. A program that changes nothing keeps running under bubblewrap. Under Landlock
//! nothing can tell before it has ended, so there it is ended after every exchange.
//!
//! A running overlay does not follow changes made to the project behind it (the kernel leaves that
//! undefined; replaced files show their old content). [`Service::outdated`] says when ader changed
//! the project since the program was started.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use ader_engine::{CallContext, HostError};
use ader_hooks::{Redactor, TaskBudgets};
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::process::{kill_process_group, Pid, Signal};
use serde_json::json;

use crate::deny::{Deny, Hidden};
use crate::exec::{
    self, command_for, exited, kill_all, nonblocking, reap, resolve_programs, ExecReq, Program,
};
use crate::fs::check_alive;
use crate::paths::Sandbox;
use crate::refusal::Refusals;
use crate::sandbox::{self, Job, OwnDir, SandboxRuntime};
use crate::stage::Stop;

/// Longest line a program may write.
pub const MAX_LINE_BYTES: usize = 16 << 20;
const POLL_INTERVAL: Duration = Duration::from_millis(20);
/// How long a program in a sandbox may take to end by itself once its stdin is closed.
const EXIT_GRACE: Duration = Duration::from_millis(500);
/// The same without a sandbox, and how long it may then take to clean up after SIGTERM. Together no longer
/// than the other: after a cancel the user waits for it.
const OPEN_EXIT_GRACE: Duration = Duration::from_millis(250);
const TERM_GRACE: Duration = Duration::from_millis(200);
/// What is kept of the start and of the end of stderr, for messages.
const STDERR_BYTES: usize = 2048;

/// What to start.
#[derive(Clone)]
pub struct ServiceProgram {
    /// A bare name, looked up where `exec` looks.
    pub name: String,
    pub args: Vec<String>,
    /// Added to what `exec` gives a program.
    pub env: Vec<(String, String)>,
    /// The user's own file names the program, which is permission enough: `allow.exec` is for scripts.
    pub global: bool,
    /// `false`: outside the sandbox. Only for a program the user's own file says this of.
    pub sandbox: bool,
}

/// Starts programs the way `exec` does, for a provider whose tools talk to a running program.
/// From [`crate::ToolHost::launcher`].
#[derive(Clone)]
pub struct Launcher {
    pub(crate) sb: Sandbox,
    pub(crate) programs: Vec<Program>,
    pub(crate) confinement: Arc<SandboxRuntime>,
    pub(crate) budgets: Arc<TaskBudgets>,
    pub(crate) deny: Arc<Deny>,
    pub(crate) redactor: Redactor,
    /// Counts the host calls that changed the project.
    pub(crate) changes: Arc<AtomicU64>,
}

impl Launcher {
    /// Starts `program` in the project root, or outside the sandbox in an empty directory. The error is the
    /// one `exec` would give: a [`ader_hooks::Violation`] for a program that is not in `allow.exec` or is
    /// denied, a used-up budget or a machine without a working sandbox.
    pub fn start(&self, program: &ServiceProgram, ctx: &CallContext<'_>) -> Result<Service, HostError> {
        let ServiceProgram { name, env, .. } = program;
        let (req, own_dir) = self.request(program).map_err(|e| HostError {
            message: e.message.strip_prefix("exec: ").unwrap_or(&e.message).to_owned(),
            ..e
        })?;
        if req.confinement.is_some() {
            self.sb.git.ensure(&self.sb, ctx, name)?;
        }
        let mut held = exec::budget(&self.budgets.exec, &req)?;
        self.deny.command(&req.cmd, &req.args)?;
        let backend = req.confinement.as_ref().map(|chosen| chosen.backend);
        let unseen = self.confinement.toolchains.out_of_reach(&self.sb, backend, &req.program);
        // Read before the mount: a change after it must not be missed.
        let seen = self.changes.load(Ordering::SeqCst);
        let hidden = match req.confinement {
            Some(_) => self.deny.hidden(&self.sb, &|| check_alive(name, ctx))?,
            None => Hidden::default(),
        };
        let (mut command, job) = command_for(&req, &self.sb, &self.confinement, env, false, false, &hidden)?;
        if let Some(own) = &own_dir {
            self.hide_project(&mut command, &own.cwd, env);
        }
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let failed = |e: io::Error| HostError::new(format!("cannot start `{name}`: {e}"));
        let (mut child, keeper) = spawn_kept(command).map_err(failed)?;
        held.spend(1);
        self.confinement.started(req.confinement.as_ref());
        let pid = i32::try_from(child.id()).ok().and_then(Pid::from_raw);
        let open = |pipe: Option<OwnedFd>| pipe.map(nonblocking).transpose();
        let pipes = (|| {
            Ok((
                open(child.stdin.take().map(Into::into))?,
                open(child.stdout.take().map(Into::into))?,
                open(child.stderr.take().map(Into::into))?,
            ))
        })();
        let mut service = Service {
            name: name.clone(),
            child,
            pid,
            helped: job.is_some() || self.confinement.starter().is_some(),
            job,
            unseen,
            stdin: None,
            stdout: None,
            stderr: None,
            pending: Vec::new(),
            scanned: 0,
            err_head: Vec::new(),
            err_tail: Vec::new(),
            refusals: Refusals::default(),
            answered: false,
            redactor: self.redactor.clone(),
            changes: self.changes.clone(),
            seen,
            over: None,
            _keeper: keeper,
            _own_dir: own_dir,
        };
        (service.stdin, service.stdout, service.stderr) = pipes.map_err(failed)?;
        Ok(service)
    }

    fn request(&self, program: &ServiceProgram) -> Result<(ExecReq, Option<OwnDir>), HostError> {
        let ServiceProgram { name, args, .. } = program;
        let dirs = self.confinement.path_dirs();
        let named =
            program.global.then(|| resolve_programs(std::slice::from_ref(name), dirs, self.sb.root()));
        if let (Some([found]), false) = (named.as_deref(), program.sandbox) {
            let own = self.confinement.own_dir()?;
            return Ok((exec::outside(found, args.clone(), own.cwd.clone())?, Some(own)));
        }
        let programs = named.as_deref().unwrap_or(&self.programs);
        let request = json!({"cmd": name, "args": args});
        Ok((exec::policy(&self.sb, programs, &self.confinement, &request)?, None))
    }

    /// Takes the ways into the project out of the environment of ader, which a shell can have set there:
    /// what a repository holds must not be run outside the sandbox.
    fn hide_project(&self, command: &mut Command, cwd: &Path, env: &[(String, String)]) {
        let own = |name: &str| env.iter().any(|(set, _)| set == name);
        if !own("PATH") {
            match std::env::join_paths(self.confinement.path_dirs()) {
                Ok(path) => command.env("PATH", path),
                Err(_) => command.env_remove("PATH"),
            };
        }
        if !own("PWD") {
            command.env("PWD", cwd);
        }
        if !own("OLDPWD") {
            command.env_remove("OLDPWD");
        }
    }
}

/// Starts the process from a thread that lives until the returned sender is dropped. The supervisor asks
/// the kernel to end it with its parent, and to the kernel the parent is the thread that started it: a
/// script's worker thread ends long before the task does.
fn spawn_kept(mut command: Command) -> io::Result<(Child, mpsc::Sender<()>)> {
    let (keeper, hold) = mpsc::channel::<()>();
    let (tx, rx) = mpsc::channel();
    thread::Builder::new().name("ader-service".into()).spawn(move || {
        if tx.send(command.spawn()).is_ok() {
            let _ = hold.recv();
        }
    })?;
    let child = rx.recv().map_err(|_| io::Error::other("the starting thread ended"))??;
    Ok((child, keeper))
}

/// Why an exchange with a [`Service`] failed. The program is of no use afterwards: drop it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceError {
    Cancelled,
    /// The time given for the exchange, or the script's, is over.
    Deadline,
    /// The helper that starts the program could not, so the program never ran; the text says why.
    NotStarted(String),
    /// The program ended or closed its output; the text says how and quotes the end of its stderr,
    /// redacted.
    Ended(String),
    /// A line longer than [`MAX_LINE_BYTES`].
    TooLong,
}

/// A running program. Dropping it ends the program and everything it started; what it changed since the
/// last [`Service::settle`] is discarded.
pub struct Service {
    name: String,
    child: Child,
    pid: Option<Pid>,
    /// `None` without a sandbox.
    job: Option<Job>,
    /// A helper started it, and says so in its own way when it could not.
    helped: bool,
    /// What it needs and the sandbox does not show, in words: the reason if it cannot be started.
    unseen: Option<String>,
    stdin: Option<File>,
    stdout: Option<File>,
    stderr: Option<File>,
    /// Output not yet returned; `pending[..scanned]` holds no line end.
    pending: Vec<u8>,
    scanned: usize,
    err_head: Vec<u8>,
    err_tail: Vec<u8>,
    /// What it wrote about refusals since the last exchange that ended well.
    refusals: Refusals,
    answered: bool,
    redactor: Redactor,
    changes: Arc<AtomicU64>,
    seen: u64,
    /// Set once the program was ended: its exit status, if there was one.
    over: Option<Option<ExitStatus>>,
    _keeper: mpsc::Sender<()>,
    /// Goes after the program has ended.
    _own_dir: Option<OwnDir>,
}

impl Service {
    /// Writes `message` and a line end. Output that arrives meanwhile is kept for [`Service::receive`], so
    /// a program that writes before it reads cannot block both sides.
    pub fn send(
        &mut self,
        message: &[u8],
        until: Instant,
        ctx: &CallContext<'_>,
    ) -> Result<(), ServiceError> {
        let line = [message, b"\n"].concat();
        let mut sent = 0;
        while sent < line.len() {
            check(until, ctx)?;
            let Some(stdin) = &mut self.stdin else { return Err(self.ended()) };
            match stdin.write(&line[sent..]) {
                Ok(n) => sent += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    self.wait(true, until);
                    self.drain()?;
                }
                Err(_) => {
                    self.stdin = None;
                    self.drain()?;
                    return Err(self.ended());
                }
            }
        }
        Ok(())
    }

    /// The next line the program writes, without its end.
    pub fn receive(&mut self, until: Instant, ctx: &CallContext<'_>) -> Result<Vec<u8>, ServiceError> {
        loop {
            if let Some(at) = self.pending[self.scanned..].iter().position(|b| *b == b'\n') {
                let end = self.scanned + at;
                if end > MAX_LINE_BYTES {
                    return Err(ServiceError::TooLong);
                }
                let mut line: Vec<u8> = self.pending.drain(..=end).collect();
                line.pop();
                self.scanned = 0;
                if !self.answered {
                    // It runs, so nothing reads the job description any more, and that holds its secrets.
                    self.answered = true;
                    if let Some(job) = &self.job {
                        job.forget_description();
                    }
                }
                return Ok(line);
            }
            self.scanned = self.pending.len();
            if self.pending.len() > MAX_LINE_BYTES {
                return Err(ServiceError::TooLong);
            }
            check(until, ctx)?;
            if self.stdout.is_none() {
                return Err(self.ended());
            }
            // Looked at before the read: what it wrote before it ended is read first.
            let gone = self.gone();
            if !gone {
                self.wait(false, until);
            }
            let before = self.pending.len();
            self.drain()?;
            if gone && self.pending.len() == before {
                self.stdout = None;
            }
        }
    }

    /// Whether a sandbox holds the program.
    pub fn is_confined(&self) -> bool {
        self.job.is_some()
    }

    /// Whether the program has not ended by itself.
    pub fn is_running(&mut self) -> bool {
        self.over.is_none() && !self.gone()
    }

    /// Whether the program has ended. Its supervisor may still be there: it cannot exit before the kernel
    /// has written the files of the overlay to the disk.
    fn gone(&mut self) -> bool {
        self.job.as_ref().is_some_and(|job| job.reaped_code().is_some()) || exited(&mut self.child, self.pid)
    }

    /// Whether ader changed the project since the program was started. It may then see old files.
    pub fn outdated(&self) -> bool {
        self.job.is_some() && self.changes.load(Ordering::SeqCst) != self.seen
    }

    /// To be called after an exchange that ended well, while the caller still holds the project lock for
    /// writing. A program that changed nothing is given back. Any other is ended and its changes are
    /// applied as after an `exec`. If they are not, that is an error of the exchange.
    pub fn settle(mut self, ctx: &CallContext<'_>) -> Result<Option<Self>, HostError> {
        if !self.job.as_ref().is_some_and(Job::touched) {
            // What it wrote before its answer can still be in the pipe.
            self.drain_stderr();
            self.refusals = Refusals::default();
            return Ok(Some(self));
        }
        let status = self.end();
        let label = |e: HostError| {
            let message = e.message.strip_prefix("exec: ").unwrap_or(&e.message);
            HostError { message: format!("`{}`: {message}", self.name), ..e }
        };
        let Some(mut job) = self.job.take() else { return Ok(None) };
        if let Some(why) = job.supervisor_report() {
            return Err(label(HostError::new(format!("the sandbox reported a failure: {why}"))));
        }
        let alive = || {
            if ctx.is_cancelled() {
                Err(Stop::Cancelled)
            } else if Instant::now() >= ctx.deadline {
                Err(Stop::ScriptDeadline)
            } else {
                Ok(())
            }
        };
        let done = job.finish(true, status.and_then(|s| s.code()), &self.err_head, &alive);
        if job.changed_project() {
            self.changes.fetch_add(1, Ordering::SeqCst);
        }
        let outcome = done.map_err(label)?;
        if let Some(conflict) = outcome.conflict {
            return Err(label(HostError::new(conflict)));
        }
        Ok(None)
    }

    /// Closes stdin, which asks the program to end, gives it a moment and then ends it with
    /// everything it started. Without a sandbox it is asked once more, with SIGTERM: there it can have
    /// something running that only it can end. Its exit status, `None` when it could not be had. Done once:
    /// after the program is reaped its process id can belong to another one.
    fn end(&mut self) -> Option<ExitStatus> {
        if let Some(status) = self.over {
            return status;
        }
        self.stdin = None;
        if self.job.is_some() {
            self.ends_within(EXIT_GRACE);
        } else if !self.ends_within(OPEN_EXIT_GRACE) {
            if let Some(pid) = self.pid {
                let _ = kill_process_group(pid, Signal::TERM);
            }
            self.ends_within(TERM_GRACE);
        }
        let there = !exited(&mut self.child, self.pid);
        kill_all(&mut self.child, self.pid, self.job.as_ref().filter(|_| there));
        let status = reap(&mut self.child, self.pid, self.job.as_ref());
        let _ = self.drain();
        self.over = Some(status);
        status
    }

    /// Waits for the program to end by itself, at most `grace`. Without a sandbox its first process can be a
    /// runner (`npx`) that goes before the server does, so there the end is when nobody holds its output any
    /// more.
    fn ends_within(&mut self, grace: Duration) -> bool {
        let until = Instant::now() + grace;
        loop {
            // What it still says is of no use, and must not fill the memory.
            let flooded = self.drain().is_err();
            self.pending.clear();
            self.scanned = 0;
            let held = self.job.is_none() && (self.stdout.is_some() || self.stderr.is_some());
            if self.gone() && !held {
                return true;
            }
            if flooded || Instant::now() >= until {
                return false;
            }
            self.wait(false, until);
        }
    }

    /// Why nothing more comes, with the program's last words.
    fn ended(&mut self) -> ServiceError {
        // It closed a pipe: whether it is about to exit is worth a moment for the message.
        let until = Instant::now() + EXIT_GRACE;
        while !self.gone() && Instant::now() < until {
            thread::sleep(Duration::from_millis(5));
        }
        let by_itself = self.gone();
        let code = self.end().and_then(|s| s.code());
        if let Some(why) = sandbox::setup_failure(code, &self.err_head).filter(|_| self.helped) {
            let what =
                if self.job.is_some() { "the sandbox could not start it" } else { "it cannot be started" };
            let cause = self.unseen.as_ref().map_or(String::new(), |cause| format!("; {cause}"));
            return ServiceError::NotStarted(format!("{what}: {why}{cause}"));
        }
        let how = match code {
            Some(code) if by_itself => format!("it exited with code {code}"),
            None if by_itself => "it was killed by a signal".to_owned(),
            _ => "it closed its input or output".to_owned(),
        };
        let last = self.last_words();
        if last.is_empty() {
            return ServiceError::Ended(how);
        }
        let hint = self.job.as_ref().and_then(|job| job.refusal_hint(code, &self.refusals.text()));
        let hint = hint.map_or(String::new(), |hint| format!("\n{hint}"));
        ServiceError::Ended(format!("{how}; stderr ends with: {last}{hint}"))
    }

    /// The end of stderr, redacted. The bytes before it are looked at as well, so that the rest of a
    /// secret that the cut goes through is not shown.
    fn last_words(&self) -> String {
        let window = &self.err_tail;
        let mut start = window.len().saturating_sub(STDERR_BYTES);
        while window.get(start).is_some_and(|b| b & 0xC0 == 0x80) {
            start += 1;
        }
        let part = start..window.len();
        let shown = self.redactor.redact_part(window, part.clone()).unwrap_or_else(|| window[part].to_vec());
        String::from_utf8_lossy(&shown).trim().to_owned()
    }

    /// Waits until a pipe is ready, at most a poll interval.
    fn wait(&self, write: bool, until: Instant) {
        let mut fds = Vec::new();
        fds.extend(self.stdout.iter().map(|f| PollFd::new(f, PollFlags::IN)));
        fds.extend(self.stderr.iter().map(|f| PollFd::new(f, PollFlags::IN)));
        if write {
            fds.extend(self.stdin.iter().map(|f| PollFd::new(f, PollFlags::OUT)));
        }
        let wait = POLL_INTERVAL.min(until.saturating_duration_since(Instant::now()));
        let timeout = Timespec { tv_sec: 0, tv_nsec: i64::from(wait.subsec_nanos()) };
        // An error (EINTR) just means the caller's loop runs once more.
        let _ = poll(&mut fds, Some(&timeout));
    }

    fn drain_stderr(&mut self) {
        let mut chunk = [0u8; 16 * 1024];
        while read_some(&mut self.stderr, &mut chunk, |bytes| {
            let room = STDERR_BYTES.saturating_sub(self.err_head.len()).min(bytes.len());
            self.err_head.extend_from_slice(&bytes[..room]);
            self.refusals.read(bytes);
            self.err_tail.extend_from_slice(bytes);
            let keep = STDERR_BYTES + self.redactor.max_secret_len();
            let excess = self.err_tail.len().saturating_sub(keep);
            self.err_tail.drain(..excess);
        }) {}
    }

    /// Reads what is there. Fails when the program writes on and on while nobody takes the lines.
    fn drain(&mut self) -> Result<(), ServiceError> {
        self.drain_stderr();
        let mut chunk = [0u8; 64 * 1024];
        while self.pending.len() <= 2 * MAX_LINE_BYTES
            && read_some(&mut self.stdout, &mut chunk, |bytes| self.pending.extend_from_slice(bytes))
        {
        }
        if self.pending.len() > 2 * MAX_LINE_BYTES {
            return Err(ServiceError::TooLong);
        }
        Ok(())
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.end();
    }
}

/// One read; `false` when there is nothing to read now. The end of the stream closes the pipe.
fn read_some(pipe: &mut Option<File>, chunk: &mut [u8], mut take: impl FnMut(&[u8])) -> bool {
    let Some(file) = pipe else { return false };
    match file.read(chunk) {
        Ok(n) if n > 0 => {
            take(&chunk[..n]);
            true
        }
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => false,
        Err(e) if e.kind() == io::ErrorKind::Interrupted => true,
        Ok(_) | Err(_) => {
            *pipe = None;
            false
        }
    }
}

fn check(until: Instant, ctx: &CallContext<'_>) -> Result<(), ServiceError> {
    if ctx.is_cancelled() {
        Err(ServiceError::Cancelled)
    } else if Instant::now() >= until.min(ctx.deadline) {
        Err(ServiceError::Deadline)
    } else {
        Ok(())
    }
}
