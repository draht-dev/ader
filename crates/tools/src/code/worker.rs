//! The parser in a process of its own.
//!
//! The parser is recursive, nothing in it limits how deep a file may nest, and a file that nests deeper
//! than the stack allows does not fail: it aborts the process. No estimate of the nesting made ahead of
//! the parse is right for every file, so the parse is moved out of the process that must not die. The ader
//! binary started again with the hidden first argument [`ROLE`] (the pattern of the sandbox helper) reads
//! files from its standard input, parses each on a stack of a fixed, generous size and writes the result
//! to its standard output. When it dies on a file, that file is a parse error, a new worker takes the
//! next one, and a call fails only when worker after worker dies.
//!
//! The worker is given the text, not a path, and nothing else: an empty environment, no descriptor but its
//! two pipes, a null standard error. A worker lives for the calls that use it and is killed and reaped when
//! the last of them ends, at the deadline, and on cancellation; it also ends by itself when its input does,
//! which is what happens when ader is killed.
//!
//! Frames, all integers little-endian. Worker to parent, once at the start: the eight bytes [`HELLO`]. Parent
//! to worker: `u32` length of the path, the path, `u64` length of the text, the text. Worker to parent: `u64`
//! length, that many bytes of JSON ([`Source`] without the counts nobody asks for).

use std::ffi::OsString;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, MutexGuard, PoisonError, TryLockError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ader_engine::{CallContext, HostError};

use super::script::Source;
use super::{error, stopped};

/// The first argument of the helper role.
pub const ROLE: &str = "__code-parse";
const HELLO: &[u8; 8] = b"ADERCP01";
/// The stack of the thread that parses in the worker. A file that needs more kills the worker, not ader.
const WORKER_STACK: usize = 256 << 20;
/// How many files in a row may kill a worker before the call is given up.
const CRASHES_IN_A_ROW: u32 = 3;
/// The longest answer taken from a worker.
const MAX_ANSWER: u64 = 1 << 30;
/// How often a waiting call looks at its deadline and at cancellation.
const POLL: Duration = Duration::from_millis(10);

/// Runs the worker if the first argument asks for it. Call it first in `main`, with the sandbox's.
pub fn dispatch<I>(args: I) -> Option<ExitCode>
where
    I: IntoIterator<Item = OsString>,
{
    let mut args = args.into_iter().skip(1);
    if args.next()? != ROLE {
        return None;
    }
    let served = thread::Builder::new().stack_size(WORKER_STACK).spawn(serve).ok()?.join();
    Some(if served.is_ok_and(|ok| ok) { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

fn serve() -> bool {
    let mut input = BufReader::new(io::stdin().lock());
    let mut output = BufWriter::new(io::stdout().lock());
    if output.write_all(HELLO).and_then(|()| output.flush()).is_err() {
        return false;
    }
    loop {
        let Ok(Some((path, text))) = read_request(&mut input) else { return false };
        let mut source = Source::analyse(&path, &text);
        source.keep_only_what_is_asked();
        let Ok(bytes) = serde_json::to_vec(&source) else { return false };
        if output
            .write_all(&(bytes.len() as u64).to_le_bytes())
            .and_then(|()| output.write_all(&bytes))
            .and_then(|()| output.flush())
            .is_err()
        {
            return false;
        }
    }
}

/// The next request; `None` at the end of the input, which is how a worker is told to stop.
fn read_request(input: &mut impl Read) -> io::Result<Option<(String, String)>> {
    let mut length = [0u8; 4];
    match input.read(&mut length[..1])? {
        0 => return Ok(None),
        _ => input.read_exact(&mut length[1..])?,
    }
    let mut path = vec![0; u32::from_le_bytes(length) as usize];
    input.read_exact(&mut path)?;
    let mut length = [0u8; 8];
    input.read_exact(&mut length)?;
    let mut text = vec![0; usize::try_from(u64::from_le_bytes(length)).map_err(io::Error::other)?];
    input.read_exact(&mut text)?;
    let text = String::from_utf8(text).map_err(io::Error::other)?;
    Ok(Some((String::from_utf8(path).map_err(io::Error::other)?, text)))
}

enum Reply {
    Hello,
    Done(Vec<u8>),
    Died,
}

struct Job {
    path: String,
    text: String,
}

/// One worker process, and the thread that talks to it.
struct Worker {
    child: Child,
    jobs: Option<Sender<Job>>,
    replies: Receiver<Reply>,
    io: Option<JoinHandle<()>>,
}

impl Worker {
    fn spawn(helper: &PathBuf) -> io::Result<Self> {
        let mut child = Command::new(helper)
            .arg(ROLE)
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            // Not in ader's own group: a ^C meant for ader is not a crash of the parser.
            .process_group(0)
            .spawn()?;
        let (Some(mut stdin), Some(mut stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other("no pipes"));
        };
        let (jobs, queue) = mpsc::channel::<Job>();
        let (reply, replies) = mpsc::channel::<Reply>();
        let io = thread::spawn(move || {
            let mut hello = [0u8; 8];
            if stdout.read_exact(&mut hello).is_err() || &hello != HELLO {
                let _ = reply.send(Reply::Died);
                return;
            }
            let _ = reply.send(Reply::Hello);
            for job in queue {
                let sent = (|| -> io::Result<Vec<u8>> {
                    stdin.write_all(&(job.path.len() as u32).to_le_bytes())?;
                    stdin.write_all(job.path.as_bytes())?;
                    stdin.write_all(&(job.text.len() as u64).to_le_bytes())?;
                    stdin.write_all(job.text.as_bytes())?;
                    stdin.flush()?;
                    let mut length = [0u8; 8];
                    stdout.read_exact(&mut length)?;
                    let length = u64::from_le_bytes(length);
                    if length > MAX_ANSWER {
                        return Err(io::Error::other("answer too long"));
                    }
                    let mut bytes = vec![0; length as usize];
                    stdout.read_exact(&mut bytes)?;
                    Ok(bytes)
                })();
                match sent {
                    Ok(bytes) => {
                        if reply.send(Reply::Done(bytes)).is_err() {
                            return;
                        }
                    }
                    Err(_) => {
                        let _ = reply.send(Reply::Died);
                        return;
                    }
                }
            }
        });
        Ok(Self { child, jobs: Some(jobs), replies, io: Some(io) })
    }

    /// The next reply, unless the call is over first.
    fn wait(&self, ctx: &CallContext<'_>) -> Result<Reply, HostError> {
        loop {
            match self.replies.recv_timeout(POLL) {
                Ok(reply) => return Ok(reply),
                Err(RecvTimeoutError::Disconnected) => return Ok(Reply::Died),
                Err(RecvTimeoutError::Timeout) => {
                    if ctx.cancel.load(Ordering::Relaxed) || Instant::now() >= ctx.deadline {
                        return Err(stopped());
                    }
                }
            }
        }
    }

    /// Kills the process, reaps it and ends the thread that talked to it.
    fn end(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.jobs = None;
        if let Some(io) = self.io.take() {
            let _ = io.join();
        }
    }
}

struct State {
    worker: Option<Worker>,
    /// Calls that may still need the worker.
    active: usize,
    /// Files in a row the parser has died on.
    crashes: u32,
}

/// Reads files, in a worker process of its own when it has the helper to start one.
pub struct Pool {
    helper: Option<PathBuf>,
    /// The process id of the worker, 0 for none; kept apart from the state, which a long parse holds.
    pid: AtomicU32,
    state: Mutex<State>,
}

/// A call's claim on the pool; the worker is killed when the last claim is let go.
pub struct Lease<'a>(&'a Pool);

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock_unconditionally();
        state.active = state.active.saturating_sub(1);
        if state.active == 0 {
            if let Some(worker) = state.worker.take() {
                self.0.pid.store(0, Ordering::Relaxed);
                worker.end();
            }
        }
    }
}

impl Pool {
    /// A pool that starts `helper`, which must run [`dispatch`] (the ader binary does).
    pub fn new(helper: PathBuf) -> Self {
        Self {
            helper: Some(helper),
            pid: AtomicU32::new(0),
            state: Mutex::new(State { worker: None, active: 0, crashes: 0 }),
        }
    }

    /// A pool that reads in this process, on this stack. For tests that are not the ader binary: a file that
    /// overflows the stack ends the process.
    pub fn in_process() -> Self {
        Self {
            helper: None,
            pid: AtomicU32::new(0),
            state: Mutex::new(State { worker: None, active: 0, crashes: 0 }),
        }
    }

    pub fn lease(&self) -> Lease<'_> {
        self.lock_unconditionally().active += 1;
        Lease(self)
    }

    fn lock_unconditionally(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The process id of the worker, while there is one.
    pub fn pid(&self) -> Option<u32> {
        Some(self.pid.load(Ordering::Relaxed)).filter(|pid| *pid != 0)
    }

    /// The lock, unless the call is over before it is free: another call may be parsing a long file.
    fn lock(&self, ctx: &CallContext<'_>) -> Result<MutexGuard<'_, State>, HostError> {
        loop {
            match self.state.try_lock() {
                Ok(state) => return Ok(state),
                Err(TryLockError::Poisoned(p)) => return Ok(p.into_inner()),
                Err(TryLockError::WouldBlock) => {
                    if ctx.cancel.load(Ordering::Relaxed) || Instant::now() >= ctx.deadline {
                        return Err(stopped());
                    }
                    thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }

    /// What the parser makes of `text`, the contents of `path`. A worker that dies on it makes the file a parse
    /// error (`crashed`); the call fails when the deadline or cancellation comes first, when the worker cannot
    /// be started, or when it has died on several files in a row.
    pub fn parse(&self, path: &str, text: &str, ctx: &CallContext<'_>) -> Result<Source, HostError> {
        let Some(helper) = &self.helper else { return Ok(Source::parse(path, text)) };
        let mut state = self.lock(ctx)?;
        let unavailable = |why: String| {
            error(
                "parser_unavailable",
                format!("the code parser cannot be run: {why}"),
                "Run the project's calls again, or read the files directly.",
            )
        };
        if state.worker.is_none() {
            let worker = Worker::spawn(helper).map_err(|e| unavailable(e.to_string()))?;
            match worker.wait(ctx) {
                Ok(Reply::Hello) => {
                    self.pid.store(worker.child.id(), Ordering::Relaxed);
                    state.worker = Some(worker);
                }
                Ok(_) => {
                    worker.end();
                    return Err(unavailable(format!("`{}` is not the ader binary", helper.display())));
                }
                Err(stop) => {
                    worker.end();
                    return Err(stop);
                }
            }
        }
        let Some(worker) = state.worker.as_ref() else { return Err(unavailable("no worker".into())) };
        let sent = worker
            .jobs
            .as_ref()
            .is_some_and(|jobs| jobs.send(Job { path: path.to_owned(), text: text.to_owned() }).is_ok());
        let reply = if sent { worker.wait(ctx) } else { Ok(Reply::Died) };
        let decoded = match reply {
            Ok(Reply::Done(bytes)) => serde_json::from_slice::<Source>(&bytes).ok(),
            Ok(_) => None,
            Err(stop) => {
                if let Some(worker) = state.worker.take() {
                    self.pid.store(0, Ordering::Relaxed);
                    worker.end();
                }
                return Err(stop);
            }
        };
        match decoded {
            Some(mut source) => {
                state.crashes = 0;
                source.reindex();
                source.complete(text);
                Ok(source)
            }
            None => {
                if let Some(worker) = state.worker.take() {
                    self.pid.store(0, Ordering::Relaxed);
                    worker.end();
                }
                state.crashes += 1;
                if state.crashes >= CRASHES_IN_A_ROW {
                    state.crashes = 0;
                    return Err(error(
                        "parser_failed",
                        format!(
                            "the code parser died on {CRASHES_IN_A_ROW} files in a row, the last `{path}`"
                        ),
                        "Read the files directly, or call again for a smaller part of the project.",
                    ));
                }
                Ok(Source::crashed(text))
            }
        }
    }
}
