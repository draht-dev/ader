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
//! two pipes (any other descriptor that ader was started with and did not mark close-on-exec is inherited:
//! closing it takes `unsafe`, and ader opens none), a null standard error. A worker lives for the calls that
//! use it and is killed, with its whole process group, and reaped when the last of them ends, at the
//! deadline, and on cancellation; it also ends by itself when its input does, which is what happens when
//! ader is killed.
//!
//! Every request has a number and the hash of its text, and the answer must say both: an answer for another
//! request (a duplicated one, a late one) is a protocol error, not a result, and the worker that sent it is
//! killed. A file that killed a worker is remembered while it is unchanged (up to [`MAX_REMEMBERED`] files, then
//! the memory is cleared); a worker that answered wrongly says nothing of the file, so that result is used by
//! the call that got it and is not kept. A file that several calls meet at once is parsed once: the cache of the
//! caller, the claim of the file and the publication of its result are one step under one lock.
//!
//! Requests and answers cross on separate threads, so that a worker that writes (a long answer, an extra one)
//! while the parent writes a long request is never waited for by a parent that is not reading.
//!
//! Frames, all integers little-endian. Worker to parent, once at the start: the eight bytes [`HELLO`]. Parent
//! to worker: `u64` number, `u64` hash of the text, `u32` length of the path, the path, `u64` length of the
//! text, the text. Worker to parent: `u64` number, `u64` hash, `u64` length, that many bytes of JSON
//! ([`Source`] without the counts nobody asks for).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use ader_engine::{CallContext, HostError};
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
use rustix::io::Errno;
use rustix::process::{kill_process_group, Pid, Signal};

use super::script::Source;
use super::{error, stopped};

/// The first argument of the helper role.
pub const ROLE: &str = "__code-parse";
const HELLO: &[u8; 8] = b"ADERCP02";
/// The stack of the thread that parses in the worker. A file that needs more kills the worker, not ader.
const WORKER_STACK: usize = 256 << 20;
/// How many files in a row may kill a worker before the call is given up.
const CRASHES_IN_A_ROW: u32 = 3;
/// How often a waiting call looks at its deadline and at cancellation.
const POLL: Duration = Duration::from_millis(10);
/// How many files that killed a worker are remembered.
const MAX_REMEMBERED: usize = 4096;

/// A hash of the text that every build of the worker agrees on.
fn hash_of(text: &[u8]) -> u64 {
    text.iter()
        .fold(0xcbf2_9ce4_8422_2325, |hash, byte| (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3))
}

/// What a worker may do wrong, for the tests of the parent.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    None,
    /// Every answer is sent twice.
    Duplicate,
    /// A file that says `CRASH_ME` ends the process.
    Marker,
    /// Every answer has the right number and hash and a body that is not JSON.
    BadJson,
    /// Every answer has the right number and hash and a length no answer has.
    Oversized,
    /// After one good answer, a reply of which only half is sent; then stdout is closed and the process lives.
    Truncate,
    /// The same for every request.
    TruncateAll,
    /// After one good answer, stdin is closed and the process lives.
    CloseInput,
    /// After one good answer, the process exits successfully.
    ExitClean,
    /// After the first request, half of the reply is sent, and the process waits for the file that `sleeper` names
    /// (here, the gate) and then exits with a failure.
    DieOnGate,
    /// A file that says `OVERSIZE` has an answer over the limit, as a file whose answer is too large has.
    Tiny,
}

/// Runs the worker if the first argument asks for it. Call it first in `main`, with the sandbox's.
pub fn dispatch<I>(args: I) -> Option<ExitCode>
where
    I: IntoIterator<Item = OsString>,
{
    run(args, Fault::None, None)
}

/// [`dispatch`] for a worker that misbehaves as its last argument says (`duplicate`, `marker`). For tests.
pub fn dispatch_faulty<I>(args: I) -> Option<ExitCode>
where
    I: IntoIterator<Item = OsString>,
{
    let args: Vec<OsString> = args.into_iter().collect();
    // The mode follows the role; a program that stays alive, for the modes that close a pipe, follows the mode.
    let fault = match args.get(2).and_then(|a| a.to_str()) {
        Some("duplicate") => Fault::Duplicate,
        Some("marker") => Fault::Marker,
        Some("badjson") => Fault::BadJson,
        Some("oversized") => Fault::Oversized,
        Some("tiny") => Fault::Tiny,
        Some("die-on-gate") => Fault::DieOnGate,
        Some("truncate") => Fault::Truncate,
        Some("truncate-all") => Fault::TruncateAll,
        Some("closein") => Fault::CloseInput,
        Some("exit0") => Fault::ExitClean,
        _ => Fault::None,
    };
    let sleeper = args.get(3).map(PathBuf::from);
    run(args, fault, sleeper)
}

fn run<I>(args: I, fault: Fault, sleeper: Option<PathBuf>) -> Option<ExitCode>
where
    I: IntoIterator<Item = OsString>,
{
    if args.into_iter().nth(1)? != ROLE {
        return None;
    }
    // A thread that cannot be started is a worker that cannot work, not a call for the rest of `main`.
    let Ok(parser) = thread::Builder::new().stack_size(WORKER_STACK).spawn(move || serve(fault, sleeper))
    else {
        return Some(ExitCode::FAILURE);
    };
    Some(if parser.join().is_ok_and(|ok| ok) { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

/// Becomes `sleeper` (a program that waits) with the given ends of the pipes, so that the process lives on with
/// one of them closed. For the faulty worker only.
fn linger(sleeper: &Option<PathBuf>, input: Stdio, output: Stdio) {
    if let Some(sleeper) = sleeper {
        let _ = Command::new(sleeper).arg("30").stdin(input).stdout(output).exec();
    }
}

fn serve(fault: Fault, sleeper: Option<PathBuf>) -> bool {
    let mut input = BufReader::new(io::stdin().lock());
    let mut output = BufWriter::new(io::stdout().lock());
    if output.write_all(HELLO).and_then(|()| output.flush()).is_err() {
        return false;
    }
    let mut served = 0;
    loop {
        let Ok(Some(request)) = read_request(&mut input) else { return false };
        served += 1;
        if fault == Fault::Marker && request.text.contains("CRASH_ME") {
            std::process::abort();
        }
        let mut source = Source::analyse(&request.path, &request.text);
        source.keep_only_what_is_asked();
        let limit = if fault == Fault::Tiny && request.text.contains("OVERSIZE") {
            0
        } else {
            answer_limit(request.text.len())
        };
        let Some(mut bytes) = fit(&source, limit) else { return false };
        let mut length = bytes.len() as u64;
        match fault {
            Fault::BadJson => {
                bytes = b"nope".to_vec();
                length = 4;
            }
            Fault::Oversized => {
                bytes.clear();
                length = u64::MAX >> 8;
            }
            _ => {}
        }
        let mut frame = Vec::with_capacity(bytes.len() + 24);
        frame.extend_from_slice(&request.number.to_le_bytes());
        frame.extend_from_slice(&hash_of(request.text.as_bytes()).to_le_bytes());
        frame.extend_from_slice(&length.to_le_bytes());
        frame.extend_from_slice(&bytes);
        if fault == Fault::DieOnGate {
            let _ = output.write_all(&frame[..frame.len().min(26)]).and_then(|()| output.flush());
            while !sleeper.as_ref().is_some_and(|gate| gate.exists()) {
                thread::sleep(Duration::from_millis(1));
            }
            return false;
        }
        if fault == Fault::TruncateAll || (fault == Fault::Truncate && served >= 2) {
            let _ = output.write_all(&frame[..frame.len().min(26)]).and_then(|()| output.flush());
            linger(&sleeper, Stdio::inherit(), Stdio::null());
            return false;
        }
        let times = if fault == Fault::Duplicate { 2 } else { 1 };
        for _ in 0..times {
            if output.write_all(&frame).and_then(|()| output.flush()).is_err() {
                return false;
            }
        }
        if served == 1 && fault == Fault::ExitClean {
            return true;
        }
        if served == 1 && fault == Fault::CloseInput {
            linger(&sleeper, Stdio::null(), Stdio::inherit());
            return false;
        }
    }
}

/// The answer for `source`, or, when it is longer than `limit` (what the parent takes, see [`answer_limit`]), the
/// answer for a file that cannot be read: a file whose answer is that large is one the parent cannot take, and
/// a short answer that says so is a result of the file, not a fault of the helper.
fn fit(source: &Source, limit: u64) -> Option<Vec<u8>> {
    let bytes = serde_json::to_vec(source).ok()?;
    if bytes.len() as u64 <= limit {
        return Some(bytes);
    }
    serde_json::to_vec(&Source::unreadable()).ok()
}

struct Request {
    number: u64,
    path: String,
    text: String,
}

fn read_u64(input: &mut impl Read) -> io::Result<u64> {
    let mut bytes = [0u8; 8];
    input.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

/// The next request; `None` at the end of the input, which is how a worker is told to stop.
fn read_request(input: &mut impl Read) -> io::Result<Option<Request>> {
    let mut first = [0u8; 1];
    if input.read(&mut first)? == 0 {
        return Ok(None);
    }
    let mut rest = [0u8; 7];
    input.read_exact(&mut rest)?;
    let number =
        u64::from_le_bytes([first[0], rest[0], rest[1], rest[2], rest[3], rest[4], rest[5], rest[6]]);
    let _hash = read_u64(input)?;
    let mut length = [0u8; 4];
    input.read_exact(&mut length)?;
    let mut path = vec![0; u32::from_le_bytes(length) as usize];
    input.read_exact(&mut path)?;
    let mut text = vec![0; usize::try_from(read_u64(input)?).map_err(io::Error::other)?];
    input.read_exact(&mut text)?;
    Ok(Some(Request {
        number,
        path: String::from_utf8(path).map_err(io::Error::other)?,
        text: String::from_utf8(text).map_err(io::Error::other)?,
    }))
}

enum Reply {
    Hello,
    Done {
        number: u64,
        hash: u64,
        bytes: Vec<u8>,
    },
    /// An answer no worker that works gives: a length over the limit. Not a property of the file.
    Bad,
    Died,
}

struct Job {
    number: u64,
    hash: u64,
    path: String,
    text: String,
}

/// Ends a worker and everything it started: it has a process group of its own, so a grandchild that holds
/// its pipes cannot outlive it. One that leaves the group lives on, holding the other ends of the pipes, but
/// the threads and descriptors of ader's ends are released (see [`Worker::end`]).
fn kill_group(pid: u32) {
    if let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) {
        let _ = kill_process_group(pid, Signal::KILL);
    }
}

/// The longest answer taken at all, whatever the file: a worker that works does not come near it (the answer for
/// a file of 8 MB of nothing but declarators is under 200 MB), and a configured `budget.max_file_kb` that allows
/// far more text must not allow a frame of that size to be asked for. A file whose answer is longer is a parse
/// error.
const MAX_ANSWER: u64 = 256 << 20;

/// The longest answer taken for a file of `text` bytes. An answer lists names and lines: a binding takes at
/// least two bytes of text (`var a,a,`) and its entry some fifty-five, so 32 bytes of answer for each byte of text
/// and a megabyte over is enough, and a helper that claims more is not believed. Within [`MAX_ANSWER`].
fn answer_limit(text: usize) -> u64 {
    (text as u64).saturating_mul(32).saturating_add(1 << 20).min(MAX_ANSWER)
}

/// A buffer of `len` zeros, or an error when there is no memory for it.
fn buffer(len: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).map_err(io::Error::other)?;
    bytes.resize(len, 0);
    Ok(bytes)
}

/// The pipes are read and written without ever waiting for good: a thread that waits on a pipe that an escaped
/// descendant holds open would never end. They are polled, and given up when `stop` is set.
fn nonblocking(fd: &impl AsFd) -> io::Result<()> {
    let flags = fcntl_getfl(fd)?;
    fcntl_setfl(fd, flags | OFlags::NONBLOCK)?;
    Ok(())
}

fn ready(fd: &impl AsFd, events: PollFlags, stop: &AtomicBool) -> io::Result<()> {
    let tick = Timespec { tv_sec: 0, tv_nsec: 50_000_000 };
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(io::Error::other("worker ended"));
        }
        match poll(&mut [PollFd::new(fd, events)], Some(&tick)) {
            Ok(0) | Err(Errno::INTR) => {}
            Ok(_) => return Ok(()),
            Err(why) => return Err(why.into()),
        }
    }
}

fn read_exact_until<F: AsFd>(fd: &F, mut buf: &mut [u8], stop: &AtomicBool) -> io::Result<()> {
    while !buf.is_empty() {
        match rustix::io::read(fd, &mut *buf) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => buf = &mut buf[n..],
            Err(Errno::AGAIN) => ready(fd, PollFlags::IN, stop)?,
            Err(Errno::INTR) => {}
            Err(why) => return Err(why.into()),
        }
    }
    Ok(())
}

fn write_all_until<F: AsFd>(fd: &F, mut buf: &[u8], stop: &AtomicBool) -> io::Result<()> {
    while !buf.is_empty() {
        match rustix::io::write(fd, buf) {
            Ok(n) => buf = &buf[n..],
            Err(Errno::AGAIN) => ready(fd, PollFlags::OUT, stop)?,
            Err(Errno::INTR) => {}
            Err(why) => return Err(why.into()),
        }
    }
    Ok(())
}

fn read_u64_until<F: AsFd>(fd: &F, stop: &AtomicBool) -> io::Result<u64> {
    let mut bytes = [0u8; 8];
    read_exact_until(fd, &mut bytes, stop)?;
    Ok(u64::from_le_bytes(bytes))
}

/// Tells a reader or writer that sends a reply that nobody is left to take it, unless `stop` ends first.
fn send_until(replies: &SyncSender<Reply>, mut reply: Reply, stop: &AtomicBool) -> bool {
    loop {
        match replies.try_send(reply) {
            Ok(()) => return true,
            Err(TrySendError::Disconnected(_)) => return false,
            Err(TrySendError::Full(back)) => {
                if stop.load(Ordering::Relaxed) {
                    return false;
                }
                reply = back;
                thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

/// One worker process, and the threads that talk to it.
struct Worker {
    child: Child,
    jobs: Sender<Job>,
    replies: Receiver<Reply>,
    next: u64,
    /// The longest answer the reader takes, for the request in flight.
    limit: Arc<AtomicU64>,
    /// Set when the worker is ended: the threads give up the pipes.
    stop: Arc<AtomicBool>,
    /// The number of the last request that was written whole, and whether a write failed.
    sent: Arc<AtomicU64>,
    failed: Arc<AtomicBool>,
}

impl Worker {
    fn spawn(helper: &PathBuf, last: &AtomicU32, inject: bool) -> io::Result<Self> {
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
        last.store(child.id(), Ordering::Relaxed);
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            Self::bury(&mut child);
            return Err(io::Error::other("no pipes"));
        };
        if let Err(why) = nonblocking(&stdin).and_then(|()| nonblocking(&stdout)) {
            Self::bury(&mut child);
            return Err(why);
        }
        let (jobs, queue) = mpsc::channel::<Job>();
        // A few answers may wait; beyond that the reader waits for the parent, which is always reading when it
        // waits for an answer.
        let (reply, replies) = mpsc::sync_channel::<Reply>(4);
        let failures = reply.clone();
        let limit = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (reading, writing) = (Arc::clone(&limit), Arc::clone(&stop));
        let sent = Arc::new(AtomicU64::new(0));
        let failed = Arc::new(AtomicBool::new(false));
        let (wrote, broke) = (Arc::clone(&sent), Arc::clone(&failed));
        let reader = if inject {
            Err(io::Error::other("injected failure"))
        } else {
            let stop = Arc::clone(&stop);
            thread::Builder::new().name("code-parse-read".into()).spawn(move || {
                let mut hello = [0u8; 8];
                if read_exact_until(&stdout, &mut hello, &stop).is_err() || &hello != HELLO {
                    send_until(&reply, Reply::Died, &stop);
                    return;
                }
                if !send_until(&reply, Reply::Hello, &stop) {
                    return;
                }
                loop {
                    let answer = (|| -> io::Result<Reply> {
                        let number = read_u64_until(&stdout, &stop)?;
                        let hash = read_u64_until(&stdout, &stop)?;
                        let length = read_u64_until(&stdout, &stop)?;
                        if length > reading.load(Ordering::Relaxed) {
                            return Ok(Reply::Bad);
                        }
                        let Ok(mut bytes) =
                            usize::try_from(length).map_err(io::Error::other).and_then(buffer)
                        else {
                            return Ok(Reply::Bad);
                        };
                        read_exact_until(&stdout, &mut bytes, &stop)?;
                        Ok(Reply::Done { number, hash, bytes })
                    })()
                    .unwrap_or(Reply::Died);
                    let last = matches!(answer, Reply::Died | Reply::Bad);
                    if !send_until(&reply, answer, &stop) || last {
                        return;
                    }
                }
            })
        };
        let writer = reader.and_then(|_| {
            let (failures, sent, failed) = (failures, wrote, broke);
            thread::Builder::new().name("code-parse-write".into()).spawn(move || {
                for job in queue {
                    let mut frame = Vec::new();
                    let sized = frame.try_reserve_exact(job.text.len() + job.path.len() + 28);
                    if sized.is_err() {
                        failed.store(true, Ordering::Relaxed);
                        send_until(&failures, Reply::Died, &writing);
                        return;
                    }
                    frame.extend_from_slice(&job.number.to_le_bytes());
                    frame.extend_from_slice(&job.hash.to_le_bytes());
                    frame.extend_from_slice(&(job.path.len() as u32).to_le_bytes());
                    frame.extend_from_slice(job.path.as_bytes());
                    frame.extend_from_slice(&(job.text.len() as u64).to_le_bytes());
                    frame.extend_from_slice(job.text.as_bytes());
                    if write_all_until(&stdin, &frame, &writing).is_err() {
                        failed.store(true, Ordering::Relaxed);
                        send_until(&failures, Reply::Died, &writing);
                        return;
                    }
                    sent.store(job.number, Ordering::Relaxed);
                }
            })
        });
        if let Err(why) = writer {
            stop.store(true, Ordering::Relaxed);
            Self::bury(&mut child);
            return Err(why);
        }
        Ok(Self { child, jobs, replies, next: 1, limit, stop, sent, failed })
    }

    fn bury(child: &mut Child) {
        kill_group(child.id());
        let _ = child.kill();
        let _ = child.wait();
    }

    /// The next reply, unless the call is over first.
    fn wait(&self, ctx: &CallContext<'_>) -> Result<Reply, HostError> {
        loop {
            match self.replies.recv_timeout(POLL) {
                Ok(reply) => return Ok(reply),
                Err(RecvTimeoutError::Disconnected) => return Ok(Reply::Died),
                Err(RecvTimeoutError::Timeout) => {
                    if ctx.is_cancelled() || Instant::now() >= ctx.deadline {
                        return Err(stopped());
                    }
                }
            }
        }
    }

    /// Whether the death of this worker, which stopped answering while request `number` was outstanding, is
    /// the file's: the process was seen to die by a signal or a non-zero exit, and the request had been written
    /// whole. A truncated or missing answer from a process that is alive or exited cleanly, a pipe that broke before
    /// the request was sent, or a death that cannot be told from either says nothing of the file.
    ///
    /// The wait is the caller's time: it ends with the deadline, a cancel or a stop, and then nothing is known, so
    /// the file is not blamed and the call is over.
    fn died_of(&mut self, number: u64, ctx: &CallContext<'_>, hold: &Hold) -> Result<bool, HostError> {
        hold.until_over(Hold::EXIT, ctx);
        let until = (Instant::now() + Duration::from_millis(300)).min(ctx.deadline);
        let mut exited = None;
        loop {
            if exited.is_none() {
                exited = self.child.try_wait().ok().flatten();
            }
            let written = self.sent.load(Ordering::Relaxed) >= number;
            if exited.is_some() && (written || self.failed.load(Ordering::Relaxed)) {
                break;
            }
            if ctx.is_cancelled() || Instant::now() >= ctx.deadline {
                return Err(stopped());
            }
            if Instant::now() >= until {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        // Once the call is over, an exit that was seen may be the one its own stop caused, and says nothing of
        // the file; this is the only check for an exit that was seen before the loop looked at the call.
        if ctx.is_cancelled() || Instant::now() >= ctx.deadline {
            return Err(stopped());
        }
        let written = self.sent.load(Ordering::Relaxed) >= number;
        Ok(written && exited.is_some_and(|status| status.signal().is_some() || !status.success()))
    }

    /// Kills the worker and what it started in its group and reaps it. The threads that talk to it give up their
    /// ends of the pipes within a tick, whoever else holds the other ends: a descendant that left the group keeps
    /// running, and nothing of ader's is held for it.
    fn end(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        Self::bury(&mut self.child);
    }
}

/// What a call that parses a file sees: one outcome, shared by the calls that wait for it.
struct Slot {
    outcome: Mutex<Option<Option<Arc<Source>>>>,
    done: Condvar,
}

impl Slot {
    /// The result, or `None` when the call that was parsing gave up and the file is nobody's.
    fn wait(&self, ctx: &CallContext<'_>) -> Result<Option<Arc<Source>>, HostError> {
        let mut outcome = self.outcome.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(done) = outcome.as_ref() {
                return Ok(done.clone());
            }
            if ctx.is_cancelled() || Instant::now() >= ctx.deadline {
                return Err(stopped());
            }
            outcome = self.done.wait_timeout(outcome, POLL).unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    fn set(&self, result: Option<Arc<Source>>) {
        *self.outcome.lock().unwrap_or_else(PoisonError::into_inner) = Some(result);
        self.done.notify_all();
    }
}

type Key = (String, u64);

/// What reading a file came to: the result and whether to remember it, or the failure of the call, with the
/// result of the file when a worker died on it.
type Led = Result<(Arc<Source>, bool), (HostError, Option<Arc<Source>>)>;

/// What the caller keeps results in: `lookup` is its cache, and `publish` puts a result there. Both run under the
/// lock of the pool, so they must not call it.
pub struct Cache<'a> {
    pub lookup: &'a dyn Fn() -> Option<Arc<Source>>,
    pub publish: &'a dyn Fn(&Arc<Source>),
}

#[derive(Default)]
struct Shared {
    inflight: HashMap<Key, Arc<Slot>>,
    /// Files that killed a worker, until they change.
    killers: HashMap<Key, Arc<Source>>,
}

enum Claim {
    Known(Arc<Source>),
    Follow(Arc<Slot>),
    Lead(Arc<Slot>),
}

thread_local! {
    /// Files in a row that killed a worker, in the call that runs on this thread.
    static CRASHES: Cell<u32> = const { Cell::new(0) };
    /// What workers that answered wrongly made of files, in the call that runs on this thread: a result that says
    /// nothing of its file stays with the call that got it, and no cache, index or memory outside it holds one.
    static LOCAL: RefCell<HashMap<Key, Arc<Source>>> = RefCell::new(HashMap::new());
}

/// The moments at which a test may hold a call (see [`Pool::hold_call`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub enum HoldAt {
    /// After the worker has started and before the first request is sent.
    Start = 1,
    /// When a worker has stopped answering, before the cause is looked for.
    Exit = 2,
}

/// What a test asks of a call: where to hold it, and whether it is held.
#[derive(Default)]
struct Hold {
    mode: AtomicU8,
    held: AtomicBool,
}

impl Hold {
    const START: u8 = HoldAt::Start as u8;
    const EXIT: u8 = HoldAt::Exit as u8;

    /// Waits, for at most five seconds, until the call is over, if a test holds calls at `moment`.
    fn until_over(&self, moment: u8, ctx: &CallContext<'_>) {
        if self.mode.load(Ordering::SeqCst) != moment {
            return;
        }
        self.held.store(true, Ordering::SeqCst);
        let until = Instant::now() + Duration::from_secs(5);
        while !(ctx.is_cancelled() || Instant::now() >= ctx.deadline) && Instant::now() < until {
            thread::sleep(Duration::from_millis(1));
        }
        self.held.store(false, Ordering::SeqCst);
    }
}

/// Reads files, in a worker process of its own when it has the helper to start one.
pub struct Pool {
    helper: Option<PathBuf>,
    /// The process id of the worker, 0 for none; kept apart from the worker, which a long parse holds.
    pid: AtomicU32,
    /// Calls that may still need the worker.
    active: Mutex<usize>,
    /// The worker; whoever holds this is parsing.
    worker: Mutex<Option<Worker>>,
    shared: Mutex<Shared>,
    requests: AtomicU64,
    crashes: AtomicU64,
    last: AtomicU32,
    inject: AtomicBool,
    hold: Hold,
}

/// A call's claim on the pool; the worker is killed when the last claim is let go.
pub struct Lease<'a>(&'a Pool);

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let pool = self.0;
        let mut active = pool.active.lock().unwrap_or_else(PoisonError::into_inner);
        *active = active.saturating_sub(1);
        if *active == 0 {
            // Nobody parses without a claim, so the lock is free; killing first keeps it so.
            kill_group(pool.pid.load(Ordering::Relaxed));
            if let Some(worker) = pool.worker.lock().unwrap_or_else(PoisonError::into_inner).take() {
                pool.pid.store(0, Ordering::Relaxed);
                worker.end();
            }
        }
    }
}

impl Pool {
    fn with(helper: Option<PathBuf>) -> Self {
        Self {
            helper,
            pid: AtomicU32::new(0),
            active: Mutex::new(0),
            worker: Mutex::new(None),
            shared: Mutex::default(),
            requests: AtomicU64::new(0),
            crashes: AtomicU64::new(0),
            last: AtomicU32::new(0),
            inject: AtomicBool::new(false),
            hold: Hold::default(),
        }
    }

    /// A pool that starts `helper`, which must run [`dispatch`] (the ader binary does).
    pub fn new(helper: PathBuf) -> Self {
        Self::with(Some(helper))
    }

    /// A pool that reads in this process, on this stack. For tests that are not the ader binary: a file that
    /// overflows the stack ends the process.
    pub fn in_process() -> Self {
        Self::with(None)
    }

    /// Starts the claim of a call, which also starts its count of files that killed a worker.
    pub fn lease(&self) -> Lease<'_> {
        *self.active.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        CRASHES.set(0);
        LOCAL.with_borrow_mut(HashMap::clear);
        Lease(self)
    }

    /// The process id of the worker, while there is one.
    pub fn pid(&self) -> Option<u32> {
        Some(self.pid.load(Ordering::Relaxed)).filter(|pid| *pid != 0)
    }

    /// The process id of the worker that was started last, whatever became of it.
    pub fn last_pid(&self) -> Option<u32> {
        Some(self.last.load(Ordering::Relaxed)).filter(|pid| *pid != 0)
    }

    /// Files sent to a worker.
    pub fn requests(&self) -> u64 {
        self.requests.load(Ordering::Relaxed)
    }

    /// Files that a worker died on, or answered for another.
    pub fn crashes(&self) -> u64 {
        self.crashes.load(Ordering::Relaxed)
    }

    /// Holds a call at the moment `at` until it is over, for tests that need the call to end exactly there.
    pub fn hold_call(&self, at: Option<HoldAt>) {
        self.hold.mode.store(at.map_or(0, |at| at as u8), Ordering::SeqCst);
    }

    /// Whether a call is held (see [`Pool::hold_call`]).
    pub fn call_is_held(&self) -> bool {
        self.hold.held.load(Ordering::SeqCst)
    }

    /// Makes the next start of a worker fail where it starts the thread that talks to it.
    pub fn fail_next_thread(&self) {
        self.inject.store(true, Ordering::Relaxed);
    }

    /// The lock of the worker, unless the call is over before it is free: another call may be parsing a long
    /// file.
    fn lock(&self, ctx: &CallContext<'_>) -> Result<MutexGuard<'_, Option<Worker>>, HostError> {
        loop {
            // A call that is over takes no free worker either: it would start a request nobody waits for.
            if ctx.is_cancelled() || Instant::now() >= ctx.deadline {
                return Err(stopped());
            }
            match self.worker.try_lock() {
                Ok(worker) => return Ok(worker),
                Err(TryLockError::Poisoned(p)) => return Ok(p.into_inner()),
                Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(1)),
            }
        }
    }

    /// The cache of the caller, the claim on the file and the publication of its result are decided under one
    /// lock: a caller that missed the cache and comes here after the result was published finds it, and one
    /// that comes while it is read waits for it.
    fn claim(&self, key: &Key, cache: &Cache<'_>) -> Claim {
        let mut shared = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(known) = shared.killers.get(key) {
            return Claim::Known(Arc::clone(known));
        }
        if let Some(cached) = (cache.lookup)() {
            return Claim::Known(cached);
        }
        if let Some(slot) = shared.inflight.get(key) {
            return Claim::Follow(Arc::clone(slot));
        }
        let slot = Arc::new(Slot { outcome: Mutex::new(None), done: Condvar::new() });
        shared.inflight.insert(key.clone(), Arc::clone(&slot));
        Claim::Lead(slot)
    }

    /// What the parser makes of `text`, the contents of `path`. A worker that dies on it makes the file a parse
    /// error (`crashed`); the call fails when the deadline or cancellation comes first, when the worker cannot
    /// be started, or when workers have died on several files in a row in this call. A file that another call is
    /// reading is waited for, not read again.
    ///
    /// Only the call that reads a file counts what happens to the worker: a call that waits for it, or finds it
    /// remembered, is not failed by it. That is the intended behavior: one bad file is one failure, however many
    /// calls meet it.
    pub fn parse(
        &self,
        path: &str,
        text: &str,
        ctx: &CallContext<'_>,
        cache: &Cache<'_>,
    ) -> Result<Arc<Source>, HostError> {
        let Some(helper) = &self.helper else {
            let source = Arc::new(Source::parse(path, text));
            (cache.publish)(&source);
            return Ok(source);
        };
        let key = (path.to_owned(), hash_of(text.as_bytes()));
        if let Some(local) = LOCAL.with_borrow(|results| results.get(&key).cloned()) {
            return Ok(local);
        }
        loop {
            let slot = match self.claim(&key, cache) {
                Claim::Known(source) => return Ok(source),
                Claim::Follow(slot) => match slot.wait(ctx)? {
                    Some(source) => return Ok(source),
                    None => continue,
                },
                Claim::Lead(slot) => slot,
            };
            let led = self.lead(helper, path, text, key.1, ctx);
            let mut shared = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
            let (outcome, result) = match led {
                // Not published, not remembered and not handed to the calls that wait: they read the file
                // themselves, with a worker of their own.
                Ok((source, _)) if source.transient => {
                    LOCAL.with_borrow_mut(|results| results.insert(key.clone(), Arc::clone(&source)));
                    (None, Ok(source))
                }
                Ok((source, remember)) => {
                    if remember {
                        Self::remember(&mut shared, &key, &source);
                    }
                    // Before the claim is let go, so that nobody who missed the cache reads the file again.
                    (cache.publish)(&source);
                    (Some(Arc::clone(&source)), Ok(source))
                }
                // A failure of the call (its deadline, no worker to start) is not the file's: the claim is let go and
                // whoever waits for the file reads it for itself. An error of the file is shared (see above).
                Err((failure, failed)) => {
                    if let Some(failed) = failed {
                        Self::remember(&mut shared, &key, &failed);
                    }
                    (None, Err(failure))
                }
            };
            shared.inflight.remove(&key);
            drop(shared);
            slot.set(outcome);
            return result;
        }
    }

    fn remember(shared: &mut Shared, key: &Key, source: &Arc<Source>) {
        if shared.killers.len() >= MAX_REMEMBERED {
            shared.killers.clear();
        }
        shared.killers.insert(key.clone(), Arc::clone(source));
    }

    /// Reads the file in a worker. The flag says whether the file is to be remembered as one that kills; a call
    /// that fails after a worker died on the file hands back the result the file has all the same.
    fn lead(&self, helper: &PathBuf, path: &str, text: &str, hash: u64, ctx: &CallContext<'_>) -> Led {
        let mut guard = self.lock(ctx).map_err(|e| (e, None))?;
        let unavailable = |why: String| {
            (
                error(
                    "parser_unavailable",
                    format!("the code parser cannot be run: {why}"),
                    "Run the project's calls again, or read the files directly.",
                ),
                None,
            )
        };
        if guard.is_none() {
            let inject = self.inject.swap(false, Ordering::Relaxed);
            let worker = Worker::spawn(helper, &self.last, inject).map_err(|e| unavailable(e.to_string()))?;
            match worker.wait(ctx) {
                Ok(Reply::Hello) => {
                    self.pid.store(worker.child.id(), Ordering::Relaxed);
                    *guard = Some(worker);
                }
                Ok(_) => {
                    worker.end();
                    return Err(unavailable(format!(
                        "`{}` did not start as the parser (it is not the ader binary, or the parser thread could not be created)",
                        helper.display()
                    )));
                }
                Err(stop) => {
                    worker.end();
                    return Err((stop, None));
                }
            }
        }
        // The call may have ended while the worker started: nothing is asked of it then.
        self.hold.until_over(Hold::START, ctx);
        if ctx.is_cancelled() || Instant::now() >= ctx.deadline {
            return Err((stopped(), None));
        }
        let Some(worker) = guard.as_mut() else { return Err(unavailable("no worker".into())) };
        let number = worker.next;
        worker.next += 1;
        self.requests.fetch_add(1, Ordering::Relaxed);
        worker.limit.store(answer_limit(text.len()), Ordering::Relaxed);
        let job = Job { number, hash, path: path.to_owned(), text: text.to_owned() };
        let reply = if worker.jobs.send(job).is_ok() { worker.wait(ctx) } else { Ok(Reply::Died) };
        let mut ended = None;
        // What the file is as far as the worker says; `None` when the worker died or lied.
        let (decoded, protocol_error) = match reply {
            Ok(Reply::Done { number: n, hash: h, bytes }) if n == number && h == hash => {
                let source = serde_json::from_slice::<Source>(&bytes).ok();
                // Text that is not an answer is the helper's fault, as an answer for another request is.
                let wrong = source.is_none();
                (source, wrong)
            }
            Ok(Reply::Done { .. } | Reply::Bad) => (None, true),
            // Only a death that is the file's is remembered (see `died_of`).
            Ok(_) => match worker.died_of(number, ctx, &self.hold) {
                Ok(attributable) => (None, !attributable),
                Err(stop) => {
                    ended = Some(stop);
                    (None, true)
                }
            },
            Err(stop) => {
                if let Some(worker) = guard.take() {
                    self.pid.store(0, Ordering::Relaxed);
                    worker.end();
                }
                return Err((stop, None));
            }
        };
        if let Some(stop) = ended {
            if let Some(worker) = guard.take() {
                self.pid.store(0, Ordering::Relaxed);
                worker.end();
            }
            return Err((stop, None));
        }
        if let Some(mut source) = decoded {
            CRASHES.set(0);
            source.reindex();
            source.complete(text);
            return Ok((Arc::new(source), false));
        }
        if let Some(worker) = guard.take() {
            self.pid.store(0, Ordering::Relaxed);
            worker.end();
        }
        drop(guard);
        self.crashes.fetch_add(1, Ordering::Relaxed);
        let mut failed = Source::crashed(text);
        failed.transient = protocol_error;
        let failed = Arc::new(failed);
        let crashes = CRASHES.get() + 1;
        CRASHES.set(crashes);
        if crashes >= CRASHES_IN_A_ROW {
            CRASHES.set(0);
            let failure = error(
                "parser_failed",
                format!("the code parser died on {CRASHES_IN_A_ROW} files in a row, the last `{path}`"),
                "Read the files directly, or call again for a smaller part of the project.",
            );
            return Err((failure, (!protocol_error).then_some(failed)));
        }
        Ok((failed, !protocol_error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_is_never_taken_beyond_the_ceiling_whatever_the_file_budget_allows() {
        assert_eq!(answer_limit(100), 32 * 100 + (1 << 20));
        assert_eq!(answer_limit(2 << 20), 32 * (2 << 20) + (1 << 20));
        // A budget of tens of gigabytes of text does not allow a frame of that size to be asked for.
        assert_eq!(answer_limit(64 << 30), MAX_ANSWER);
        assert!(answer_limit(usize::MAX) <= MAX_ANSWER);
    }

    #[test]
    fn an_answer_over_the_limit_is_a_short_answer_that_the_file_cannot_be_read() {
        let source = Source::parse("a.ts", "export const a = 1;");
        let whole = fit(&source, u64::MAX).unwrap_or_default();
        let short = fit(&source, 10).unwrap_or_default();
        assert!(!whole.is_empty() && short.len() <= whole.len() + 64);
        let read: Source = serde_json::from_slice(&short).unwrap_or_default();
        assert!(read.parse_error && !read.crashed);
        assert!(!serde_json::from_slice::<Source>(&whole).unwrap_or_default().parse_error);
    }

    #[test]
    fn a_call_that_is_over_takes_neither_a_free_worker_nor_a_request() {
        let pool = Pool::new(PathBuf::from("/nonexistent/helper"));
        let cancel = AtomicBool::new(true);
        let ctx = CallContext::new(Instant::now() + Duration::from_secs(60), &cancel);
        assert!(pool.lock(&ctx).is_err_and(|e| e.message.contains("stopped")));
        let lookup = || None;
        let publish = |_: &Arc<Source>| {};
        let err =
            pool.parse("a.ts", "export const a = 1", &ctx, &Cache { lookup: &lookup, publish: &publish });
        assert!(err.is_err_and(|e| e.message.contains("stopped")));
        assert_eq!(pool.requests(), 0);
    }

    #[test]
    fn a_buffer_that_cannot_be_had_is_an_error_not_an_abort() {
        assert!(buffer(16).is_ok_and(|b| b == [0; 16]));
        assert!(buffer(usize::MAX >> 1).is_err());
    }
}
