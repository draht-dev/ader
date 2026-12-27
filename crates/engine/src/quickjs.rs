//! QuickJS backend (via `rquickjs`).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::os::fd::OwnedFd;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use rquickjs::context::EvalOptions;
use rquickjs::loader::ImportAttributes;
use rquickjs::module::Declared;
use rquickjs::{
    ArrayBuffer, Context, Ctx, Error as JsError, Exception, Function, Module, Object, Promise, Runtime,
    Value as JsValue,
};
use serde_json::{json, Map, Value};

use crate::bound::{self, ERROR_FLOOR};
use crate::names;
use crate::output::{Collected, Sink};
use crate::source;
use crate::{CallContext, Engine, ErrorKind, Host, Limits, Outcome, ScriptError, Store, Truncation};

const PRELUDE: &str = include_str!("prelude.js");
const PRELUDE_FILE: &str = "prelude";
const SCRIPT_FILE: &str = "script";
/// Stack the QuickJS code may use; deeper recursion raises a normal `InternalError`.
const JS_STACK_BYTES: usize = 512 * 1024;
/// Thread stack: the JS stack plus room for native frames of the interpreter and host calls.
const THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;
const BYTES_PER_TOKEN: u64 = 4;
/// Largest value `store()` accepts, as serialized JSON.
const MAX_STORE_VALUE_BYTES: usize = 256 * 1024;
/// Largest total the store may hold, as serialized JSON with the keys.
const MAX_STORE_BYTES: usize = 1024 * 1024;
/// Deadline used when `start + time` is not representable.
const FALLBACK_DEADLINE: Duration = Duration::from_secs(365 * 24 * 60 * 60);
/// How often the caller thread looks at the cancel flag, and the script thread at its stop flag.
const CANCEL_POLL: Duration = Duration::from_millis(5);
/// How often a worker held back by the reply budget looks again.
/// Refusal reports the caller has not handled yet. A script that keeps calling while its pending
/// calls are full waits at this many, so the reports (queued outside the script's heap) stay
/// bounded; the wait ends with the deadline or the cancel flag.
const MAX_UNREPORTED_REFUSALS: usize = 256;
/// The most refusal reports any run in this test process had queued at once.
#[cfg(test)]
static PEAK_REFUSALS: AtomicUsize = AtomicUsize::new(0);
/// The name of the discovery call, which the prelude makes under `api(...)`.
const API_FUNCTION: &str = "@api";
/// The name in a refusal report is cut here when it is not one the host knows: it comes from the
/// script.
const MAX_REPORTED_NAME: usize = 256;
const WAIT_FOR_ROOM: Duration = Duration::from_millis(2);
/// Host calls a script may have started and not yet seen answered. The arguments of a call live
/// in the Rust heap, outside the runtime's memory limit, so the number of waiting calls is capped.
const MAX_PENDING_CALLS: usize = 1024;
/// Total serialized arguments of waiting calls; a call is always accepted when none is waiting.
const MAX_PENDING_ARG_BYTES: usize = 64 * 1024 * 1024;
/// Smallest reply cap in force: the error that replaces an oversized reply has to fit.
const MIN_REPLY_BYTES: usize = 256;

/// Runs scripts as JavaScript in QuickJS, one fresh runtime on its own thread per run.
///
/// A host call returns a pending promise at once and runs on a pool of at most
/// [`Limits::concurrent_calls`] threads, so calls under `Promise.all` overlap. The script thread
/// resolves each promise as its answer arrives. Calls the script never awaited are waited for
/// when it ends successfully (within the time limit) and told to stop when it fails.
pub struct QuickJs;

impl Engine for QuickJs {
    fn name(&self) -> &'static str {
        "quickjs"
    }

    fn run(
        &self,
        source: &str,
        host: Arc<dyn Host>,
        limits: &Limits,
        store: &mut Store,
        cancel: &AtomicBool,
    ) -> Outcome {
        let start = Instant::now();
        let parsed = match source::parse(source) {
            Ok(parsed) => parsed,
            Err(message) => {
                let error = ScriptError::new(ErrorKind::Source, "SourceError", message);
                let error = bounded(error, limits.output_bytes.max(ERROR_FLOOR)).0;
                return outcome(start, Collected::empty(), Some(error));
            }
        };
        let time = parsed.timeout.map_or(limits.time, |t| t.min(limits.time));
        let output_cap = parsed.max_output_tokens.map_or(limits.output_bytes, |t| {
            limits.output_bytes.min(usize::try_from(t.saturating_mul(BYTES_PER_TOKEN)).unwrap_or(usize::MAX))
        });
        // A time limit too large for `Instant` means "no limit worth enforcing".
        let deadline =
            start.checked_add(time).or_else(|| start.checked_add(FALLBACK_DEADLINE)).unwrap_or(start);
        let max_workers = limits.concurrent_calls.max(1);
        let (calls, requests) = mpsc::channel::<Msg>();
        let (answers, results) = mpsc::channel::<Reply>();
        let outstanding = Arc::new(AtomicUsize::new(0));
        let refusals = Arc::new(AtomicUsize::new(0));
        let job = Job {
            code: parsed.code,
            deadline,
            time,
            memory_bytes: limits.memory_bytes,
            output_cap,
            spill_dir: limits.spill_dir.clone(),
            spill_dir_fd: limits.spill_dir_fd.clone(),
            spill_bytes: limits.spill_bytes,
            spill_mask: limits.spill_mask.clone(),
            store: store.clone(),
            host: host.clone(),
            calls: calls.clone(),
            outstanding: outstanding.clone(),
            refusals: refusals.clone(),
            #[cfg(test)]
            after_refusal_wait: AFTER_REFUSAL_WAIT.with(|hook| hook.borrow().clone()),
            #[cfg(test)]
            in_refusal_wait: IN_REFUSAL_WAIT.with(|hook| hook.borrow().clone()),
        };
        // Quickjs closures must be `'static`, so the script thread cannot borrow `cancel`. It
        // sees the flag through `stop`, which this thread updates at least every `CANCEL_POLL`.
        // Host calls get `stop` as their cancel flag, and it is also set when the script ends, so
        // calls still running are told to stop.
        let stop = Arc::new(AtomicBool::new(cancel.load(Ordering::SeqCst)));
        let (tasks, queue) = mpsc::channel::<Task>();
        let queue = Mutex::new(queue);
        let active = AtomicUsize::new(0);
        let pool = Pool {
            queue: &queue,
            active: &active,
            outstanding: &outstanding,
            host: &*host,
            deadline,
            cancel,
            stop: &stop,
            output_cap,
            max_reply: limits.max_reply_bytes.max(MIN_REPLY_BYTES),
            // 0 would hold every call back for good; one reply at a time is the smallest useful budget.
            max_pending_replies: limits.max_pending_reply_bytes.max(1),
        };
        let joined = thread::scope(|scope| {
            // Refusals are reported on a thread of their own: the loop below relays the cancel flag
            // and feeds the pool, and neither may wait for a host callback. The script waits for
            // room in this queue (at most MAX_UNREPORTED_REFUSALS), and that wait ends at the
            // deadline or the cancel flag, whatever the host is doing. It starts before the
            // script, so a failed start is an error of the run and nothing has begun.
            let (reports, reported) = mpsc::channel::<Report>();
            let reporter = if reporter_failure_injected() {
                Err(std::io::Error::other("injected spawn failure"))
            } else {
                let host = pool.host;
                let refusals = &refusals;
                let stop = &stop;
                thread::Builder::new().name("ader-refusals".into()).spawn_scoped(scope, move || {
                    for report in reported {
                        // The script has its error already; a host that panics while reporting loses
                        // the report, not the run. The callback gets the stop flag and must return
                        // promptly once it is set: `run` returns when every callback has.
                        let ctx = CallContext { deadline, cancel, stop: Some(stop), seq: report.seq };
                        let _ = catch_unwind(AssertUnwindSafe(|| report_refusal(host, &report, &ctx)));
                        // The slot is freed only once a cancel is on the flag the script reads: the
                        // script that waits for room must not find it before it can see the stop,
                        // or a call made after the cancel would still be numbered.
                        if cancel.load(Ordering::SeqCst) {
                            stop.store(true, Ordering::SeqCst);
                        }
                        refusals.fetch_sub(1, Ordering::SeqCst);
                    }
                })
            };
            reporter.map_err(|e| format!("cannot start the refusal reporter thread: {e}"))?;
            let relay = stop.clone();
            let spawned = thread::Builder::new()
                .name("ader-quickjs".into())
                .stack_size(THREAD_STACK_BYTES)
                .spawn_scoped(scope, move || {
                    // Stops the host calls and tells the loop below that the script thread ended, also
                    // when it panicked.
                    let _finished = Finished { calls, stop: relay.clone() };
                    execute(job, relay, results)
                })
                .map_err(|e| format!("cannot start the script thread: {e}"))?;
            let mut workers = 0usize;
            let mut fallbacks: VecDeque<(u32, String)> = VecDeque::new();
            loop {
                if cancel.load(Ordering::SeqCst) {
                    stop.store(true, Ordering::SeqCst);
                }
                while let Some((id, message)) = fallbacks.front() {
                    if !pool.try_send_fallback(&answers, *id, message, || spawned.is_finished()) {
                        break;
                    }
                    fallbacks.pop_front();
                }
                match requests.recv_timeout(CANCEL_POLL) {
                    Ok(Msg::Call { id, name, args }) => {
                        // Messages arrive in the order the script made its calls, so numbering here (before
                        // the pool, where calls race) keeps the script's order. A call that is skipped
                        // or fails below keeps its number: gaps are fine, repeats are not.
                        // Like `host.call`, the numbering is host code: a panic fails this call only.
                        // The failure is answered by a worker like any other reply, so that it is
                        // held back by the reply budget the same way.
                        let numbered = catch_unwind(AssertUnwindSafe(|| pool.host.call_number()));
                        let numbering_failed = numbered.is_err();
                        let seq = numbered.unwrap_or(None);
                        active.fetch_add(1, Ordering::SeqCst);
                        if workers < max_workers && workers < active.load(Ordering::SeqCst) {
                            let for_worker = answers.clone();
                            let started = if spawn_failure_injected() {
                                Err(std::io::Error::other("injected spawn failure"))
                            } else {
                                thread::Builder::new()
                                    .name("ader-host-call".into())
                                    .spawn_scoped(scope, move || pool.work(&for_worker))
                            };
                            match started {
                                Ok(_) => {
                                    workers += 1;
                                    // The calls that found no thread are answered by a worker, like
                                    // any other, before the ones that came after: they leave the
                                    // calling thread's hands, which keeps the budget's bound
                                    // (workers are the only repliers from here on).
                                    for (id, message) in fallbacks.drain(..) {
                                        active.fetch_add(1, Ordering::SeqCst);
                                        let _ = tasks.send(Task {
                                            id,
                                            seq: None,
                                            numbering_failed: false,
                                            spawn_error: Some(message),
                                            name: String::new(),
                                            args: String::new(),
                                        });
                                    }
                                }
                                // Without a single worker nobody would answer this call.
                                Err(e) if workers == 0 => {
                                    active.fetch_sub(1, Ordering::SeqCst);
                                    // Answered when the reply budget has room, which the script
                                    // makes by taking replies: this loop must go on meanwhile, or
                                    // a script waiting for its refusals to be reported (which
                                    // this loop forwards) and this wait would wait for each other.
                                    let message = format!("cannot start a host call thread: {e}");
                                    fallbacks.push_back((id, message));
                                    continue;
                                }
                                Err(_) => {}
                            }
                        }
                        let _ = tasks.send(Task { id, seq, numbering_failed, spawn_error: None, name, args });
                    }
                    Ok(Msg::Refused { name, known, message }) => {
                        // Numbered here, in the order of the script's calls; reported by the
                        // reporter thread.
                        // A numbering that panics gives the report no number; the refusal the script
                        // got is still reported, once.
                        let seq = catch_unwind(AssertUnwindSafe(|| pool.host.call_number())).unwrap_or(None);
                        let report = Report { function: name, known, seq, message };
                        if reports.send(report).is_err() {
                            refusals.fetch_sub(1, Ordering::SeqCst);
                        }
                    }
                    Ok(Msg::Finished) | Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {}
                }
            }
            // Calls still running see the flag; closing the queue lets idle workers return, and
            // the scope joins every one of them before `run` returns.
            stop.store(true, Ordering::SeqCst);
            drop(tasks);
            // The script is over: what still waits for its answer gets the empty one.
            for (id, message) in fallbacks {
                pool.send_fallback(&answers, id, &message);
            }
            // The reporter ends when what it was given is reported; the scope joins it.
            drop(reports);
            spawned.join().map_err(|_| "the script thread died".to_owned())
        });
        #[cfg(test)]
        {
            let key = Arc::as_ptr(&outstanding) as usize;
            let peak = PEAKS.lock().unwrap_or_else(PoisonError::into_inner).remove(&key).unwrap_or(0);
            PEAK_OUTSTANDING.with(|cell| cell.set(peak));
        }
        match joined {
            Ok(done) => {
                // The script may have finished while the cancel flag was already set but not yet
                // relayed; the store is only committed for a run that really completed.
                // The same goes for a deadline that passed while the script finished or its result
                // was being built: such a run is a timeout, not a success.
                let error = done
                    .error
                    .or_else(|| cancel.load(Ordering::SeqCst).then(cancelled))
                    .or_else(|| (Instant::now() >= deadline).then(|| timeout_error(time)));
                if let (None, Some(new_store)) = (&error, done.store) {
                    *store = new_store;
                }
                let own = parsed.timeout.filter(|own| *own < limits.time);
                let error = match (error, own) {
                    (Some(e), Some(own)) if e.kind == ErrorKind::Timeout => Some(e.of_own_limit(own)),
                    (error, _) => error,
                };
                outcome(start, done.output, error)
            }
            Err(message) => outcome(start, Collected::empty(), Some(ScriptError::engine(message))),
        }
    }
}

/// Script-thread-to-caller messages: host calls run on the pool the caller thread manages.
enum Msg {
    /// `args` stays serialized until a worker runs the call: a parsed `Value` is several times larger.
    Call {
        id: u32,
        name: String,
        args: String,
    },
    /// A call the script made that was refused before it was queued (too many waiting). It is
    /// numbered and reported like any call; the script gets the error from the engine.
    Refused {
        /// The function's name when the host knows it; else the start of what the script called
        /// (cut at `MAX_REPORTED_NAME` bytes), for display only.
        name: String,
        known: bool,
        message: String,
    },
    Finished,
}

/// A refusal waiting to be reported to the host.
struct Report {
    function: String,
    known: bool,
    seq: Option<u64>,
    message: String,
}

/// Hands a refusal to the callback for its kind of name.
fn report_refusal(host: &dyn Host, report: &Report, ctx: &CallContext<'_>) {
    if report.known {
        host.call_refused(&report.function, report.seq, &report.message, ctx);
    } else {
        host.call_refused_unknown(&report.function, report.seq, &report.message, ctx);
    }
}

/// A host call waiting for a pool worker.
struct Task {
    id: u32,
    /// The call's number, taken in script order; see [`Host::call_number`].
    seq: Option<u64>,
    /// `call_number` panicked: the call is answered with an error and never runs.
    numbering_failed: bool,
    /// No thread could be started for this call before a worker existed: the first free worker
    /// answers it with this error, ahead of the calls that came after.
    spawn_error: Option<String>,
    name: String,
    args: String,
}

/// The JSON answer to call `id`, sent back to the script thread.
struct Reply {
    id: u32,
    text: String,
}

/// Ends the script thread's part of the run when dropped, also by a panic. The stop flag is set
/// here, on the script thread, and not by the caller's loop: that loop may still be busy with
/// messages queued before [`Msg::Finished`] (refused calls are reported synchronously by the host),
/// and in that time a running call would still see a live script and start its side effect.
struct Finished {
    calls: mpsc::Sender<Msg>,
    stop: Arc<AtomicBool>,
}

impl Drop for Finished {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.calls.send(Msg::Finished);
    }
}

/// What a pool worker needs; shared by reference between the workers of one run.
#[derive(Clone, Copy)]
struct Pool<'a> {
    queue: &'a Mutex<mpsc::Receiver<Task>>,
    /// Calls queued or running.
    active: &'a AtomicUsize,
    host: &'a dyn Host,
    /// Reply bytes sent and not yet taken by the script thread.
    outstanding: &'a AtomicUsize,
    deadline: Instant,
    /// The caller's own flag: seen here at once, not through the 5 ms relay.
    cancel: &'a AtomicBool,
    stop: &'a AtomicBool,
    output_cap: usize,
    max_reply: usize,
    max_pending_replies: usize,
}

impl Pool<'_> {
    /// Takes calls off the queue until it is closed.
    fn work(self, answers: &mpsc::Sender<Reply>) {
        loop {
            let task = self.queue.lock().unwrap_or_else(PoisonError::into_inner).recv();
            let Ok(Task { id, seq, numbering_failed, spawn_error, name, args }) = task else { return };
            // Looked at with the task in hand: a check made while idle is stale by the time one
            // arrives.
            self.wait_for_room();
            let text = if let Some(message) = spawn_error {
                self.spawn_failure(&message)
            } else if numbering_failed {
                self.numbering_failure(&name)
            } else {
                self.dispatch(&name, &args, seq)
            };
            send_reply(self.outstanding, answers, Reply { id, text });
            self.active.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// The answer to a call for which no thread could be started.
    fn spawn_failure(&self, message: &str) -> String {
        if self.halted() {
            return HALTED_REPLY.into();
        }
        failure_reply(message, self.max_reply)
    }

    /// The answer to a call whose number the host panicked on: it did not reach the host.
    fn numbering_failure(&self, name: &str) -> String {
        if self.halted() {
            return HALTED_REPLY.into();
        }
        failure_reply(&format!("host function `{name}` panicked"), self.max_reply)
    }

    /// Whether the run is over for new work: cancelled (the relay flag is set on the way, so
    /// calls that are running see it) or past the deadline.
    fn halted(&self) -> bool {
        if self.cancel.load(Ordering::SeqCst) {
            self.stop.store(true, Ordering::SeqCst);
        }
        self.stop.load(Ordering::SeqCst) || Instant::now() >= self.deadline
    }

    /// Backpressure: no new call starts while the replies not yet taken fill the budget. Ends
    /// early on cancel or deadline, so the queue can be drained by skipping.
    fn wait_for_room(&self) {
        while self.outstanding.load(Ordering::SeqCst) >= self.max_pending_replies && !self.halted() {
            #[cfg(test)]
            if let Some(waiting) = ON_REPLY_WAIT.take() {
                let _ = waiting.send(());
            }
            thread::sleep(WAIT_FOR_ROOM);
        }
    }

    /// Sends the answer to a call that found no thread, if the budget admits it now; false when
    /// it has to wait. Only used while no worker exists (the first one takes over what is
    /// waiting), so the calling thread is then the only replier and its check and charge, one
    /// step, keep the budget's bound. It never blocks, so the thread can go on forwarding
    /// refusals meanwhile. A finished run is answered at once with the empty reply, which costs
    /// nothing.
    fn try_send_fallback(
        &self,
        answers: &mpsc::Sender<Reply>,
        id: u32,
        message: &str,
        script_over: impl Fn() -> bool,
    ) -> bool {
        if self.halted() || script_over() {
            self.send_fallback(answers, id, message);
            return true;
        }
        let text = failure_reply(message, self.max_reply);
        let bytes = charge(&text);
        let reserved = self.outstanding.try_update(Ordering::SeqCst, Ordering::SeqCst, |held| {
            (held < self.max_pending_replies).then(|| held + bytes)
        });
        let Ok(before) = reserved else { return false };
        note_peak(self.outstanding, before + bytes);
        deliver(self.outstanding, answers, Reply { id, text }, bytes);
        true
    }

    fn send_fallback(&self, answers: &mpsc::Sender<Reply>, id: u32, message: &str) {
        let text =
            if self.halted() { HALTED_REPLY.to_owned() } else { failure_reply(message, self.max_reply) };
        send_reply(self.outstanding, answers, Reply { id, text });
    }

    /// Runs one call unless the run is halted, and checks again once it returns, so a cancel
    /// or deadline that came during the call reaches the script thread before the reply does.
    fn dispatch(&self, name: &str, args: &str, seq: Option<u64>) -> String {
        self.dispatch_with(name, args, seq, |text| serde_json::from_str(text).unwrap_or(Value::Null))
    }

    fn dispatch_with(
        &self,
        name: &str,
        args: &str,
        seq: Option<u64>,
        parse: impl FnOnce(&str) -> Value,
    ) -> String {
        if self.halted() {
            return HALTED_REPLY.into();
        }
        // Parsing a large argument takes time of its own, so look again before the host is entered.
        let args = parse(args);
        if self.halted() {
            return HALTED_REPLY.into();
        }
        let text = serve(
            self.host,
            name,
            args,
            (self.deadline, self.cancel, self.stop),
            seq,
            self.output_cap,
            self.max_reply,
        );
        self.halted();
        text
    }
}

fn timeout_error(time: Duration) -> ScriptError {
    ScriptError::new(
        ErrorKind::Timeout,
        "Timeout",
        format!("the script exceeded the time limit of {}", format_duration(time)),
    )
}

fn cancelled() -> ScriptError {
    ScriptError::new(ErrorKind::Cancelled, "Cancelled", "the task was cancelled")
}

/// What a call that was skipped because the run is over is answered with. The script is ending,
/// so these are not charged to the reply budget; at most [`MAX_PENDING_CALLS`] of them exist.
const HALTED_REPLY: &str = "{}";

/// Bytes of the reply budget a reply takes.
fn charge(text: &str) -> usize {
    if text == HALTED_REPLY {
        0
    } else {
        text.len()
    }
}

/// Every reply goes through here, so that bytes are charged to `outstanding` exactly once and
/// refunded exactly once (by [`refund_reply`] when the script thread takes it, or here when the
/// script thread is gone).
fn send_reply(outstanding: &AtomicUsize, answers: &mpsc::Sender<Reply>, reply: Reply) {
    let bytes = charge(&reply.text);
    let held = outstanding.fetch_add(bytes, Ordering::SeqCst) + bytes;
    note_peak(outstanding, held);
    deliver(outstanding, answers, reply, bytes);
}

/// Sends a reply whose `bytes` are already charged; takes the charge back if nobody receives it.
fn deliver(outstanding: &AtomicUsize, answers: &mpsc::Sender<Reply>, reply: Reply, bytes: usize) {
    if answers.send(reply).is_err() {
        refund_reply(outstanding, bytes);
    }
}

fn refund_reply(outstanding: &AtomicUsize, bytes: usize) {
    let refunded = outstanding.try_update(Ordering::SeqCst, Ordering::SeqCst, |held| held.checked_sub(bytes));
    debug_assert!(refunded.is_ok(), "reply accounting went below zero");
}

#[cfg(test)]
thread_local! {
    // Makes the next worker spawns of this thread fail, in unit tests.
    static FAIL_SPAWNS: Cell<usize> = const { Cell::new(0) };
    static ON_REPLY_WAIT: Cell<Option<mpsc::Sender<()>>> = const { Cell::new(None) };
    // Makes the next refusal reporter start of this thread fail.
    static FAIL_REPORTER: Cell<bool> = const { Cell::new(false) };
    // The most reply bytes the last run of this thread had outstanding at once, workers' and
    // fallback replies together.
    static PEAK_OUTSTANDING: Cell<usize> = const { Cell::new(0) };
    // Runs on the script thread when a refused call has waited for room, before the stop check.
    static AFTER_REFUSAL_WAIT: RefCell<Option<RefusalWaitHook>> = const { RefCell::new(None) };
    // Runs on the script thread at every turn of the wait for room in the report queue.
    static IN_REFUSAL_WAIT: RefCell<Option<RefusalWaitHook>> = const { RefCell::new(None) };
}

#[cfg(test)]
type RefusalWaitHook = Arc<dyn Fn(&Shared) + Send + Sync>;

/// Peaks of `outstanding` per run, keyed by the counter's address, for tests.
#[cfg(test)]
static PEAKS: Mutex<std::collections::BTreeMap<usize, usize>> = Mutex::new(std::collections::BTreeMap::new());

#[cfg(test)]
fn note_peak(outstanding: &AtomicUsize, held: usize) {
    let mut peaks = PEAKS.lock().unwrap_or_else(PoisonError::into_inner);
    let peak = peaks.entry(std::ptr::from_ref(outstanding) as usize).or_insert(0);
    *peak = (*peak).max(held);
}

#[cfg(not(test))]
fn note_peak(_outstanding: &AtomicUsize, _held: usize) {}

#[cfg(test)]
fn reporter_failure_injected() -> bool {
    FAIL_REPORTER.with(|fail| fail.replace(false))
}

#[cfg(not(test))]
fn reporter_failure_injected() -> bool {
    false
}

#[cfg(test)]
fn spawn_failure_injected() -> bool {
    FAIL_SPAWNS.with(|left| {
        let fail = left.get() > 0;
        left.set(left.get().saturating_sub(1));
        fail
    })
}

#[cfg(not(test))]
fn spawn_failure_injected() -> bool {
    false
}

/// A failure reply of at most `cap` bytes: the message is cut when it would not fit.
fn failure_reply(message: &str, cap: usize) -> String {
    let render = |m: &str| json!({ "ok": false, "name": "Error", "message": m, "fields": {} }).to_string();
    let mut end = message.len();
    loop {
        let text = render(&message[..end]);
        if text.len() <= cap || end == 0 {
            return text;
        }
        // An escaped byte takes at most 6 bytes, so this always makes progress.
        end -= ((text.len() - cap) / 6).max(1).min(end);
        while !message.is_char_boundary(end) {
            end -= 1;
        }
    }
}

/// Runs one host call and returns the JSON reply for the prelude. A stop seen before the call
/// skips it; the script thread then ends the script as it does for a passed deadline.
/// `flags` are the deadline, the caller's own cancel flag and the engine's stop flag; the host
/// sees the first two directly, so a cancel reaches it with no relay in between.
fn serve(
    host: &dyn Host,
    name: &str,
    args: Value,
    flags: (Instant, &AtomicBool, &AtomicBool),
    seq: Option<u64>,
    error_cap: usize,
    max_reply: usize,
) -> String {
    let (deadline, cancel, stop) = flags;
    let ctx = CallContext { deadline, cancel, stop: Some(stop), seq };
    let result = catch_unwind(AssertUnwindSafe(|| host.call(name, args, &ctx)));
    // The envelope borrows what the host returned, so serializing it makes no second copy of a
    // large value before the capped writer sees it. (The keys are in the order `json!` gives them.)
    let failed;
    let envelope = match &result {
        Ok(Ok(value)) => Envelope::Ok { ok: true, value },
        Ok(Err(e)) => {
            failed = bound::bound(&e.name, &e.message, &e.fields, error_cap.max(ERROR_FLOOR));
            Envelope::Err { fields: &failed.fields, message: &failed.message, name: &failed.name, ok: false }
        }
        // The payload is not forwarded: it may hold anything the host function saw. (Rust's default
        // panic hook still prints it to stderr, the user's terminal.)
        Err(_) => {
            failed = bound::Bounded {
                name: "Error".into(),
                message: format!("host function `{name}` panicked"),
                fields: Map::new(),
                omitted: 0,
            };
            Envelope::Err { fields: &failed.fields, message: &failed.message, name: &failed.name, ok: false }
        }
    };
    // Written into a buffer that refuses to grow past the cap, so a reply that is too large is
    // never held in full as text.
    let mut capped = Capped { text: Vec::new(), cap: max_reply };
    if serde_json::to_writer(&mut capped, &envelope).is_err() {
        return failure_reply(
            &format!("the reply of `{name}` is over {max_reply} bytes; a host reply may hold at most {max_reply} bytes"),
            max_reply,
        );
    }
    String::from_utf8(capped.text).unwrap_or_default()
}

/// What a host call answers, as the script's side reads it.
#[derive(serde::Serialize)]
#[serde(untagged)]
enum Envelope<'a> {
    Ok { ok: bool, value: &'a Value },
    Err { fields: &'a Map<String, Value>, message: &'a str, name: &'a str, ok: bool },
}

/// A write target that takes at most `cap` bytes.
struct Capped {
    text: Vec<u8>,
    cap: usize,
}

impl std::io::Write for Capped {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.text.len() + bytes.len() > self.cap {
            return Err(std::io::Error::other("over the cap"));
        }
        self.text.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// What the model may see of an error, and the complete text when something was cut.
struct Full {
    text: String,
    omitted: u64,
}

fn bounded(error: ScriptError, allowance: usize) -> (ScriptError, Option<Full>) {
    let b = bound::bound(&error.name, &error.message, &error.fields, allowance);
    let full = (b.omitted > 0).then(|| Full {
        text: bound::full_text(&error.name, &error.message, &error.fields),
        omitted: b.omitted,
    });
    (ScriptError { name: b.name, message: b.message, fields: b.fields, ..error }, full)
}

fn outcome(start: Instant, output: Collected, error: Option<ScriptError>) -> Outcome {
    let truncated = (output.omitted_bytes > 0 || output.full_output.is_some()).then_some(Truncation {
        omitted_bytes: output.omitted_bytes,
        full_output: output.full_output,
        full_output_complete: output.complete,
        written_bytes: output.written_bytes,
    });
    Outcome { ok: error.is_none(), duration: start.elapsed(), output: output.text, truncated, error }
}

impl Collected {
    fn empty() -> Self {
        Self { text: String::new(), omitted_bytes: 0, full_output: None, written_bytes: 0, complete: false }
    }
}

impl ScriptError {
    fn new(kind: ErrorKind, name: &str, message: impl Into<String>) -> Self {
        Self { kind, name: name.into(), message: message.into(), line: None, fields: Map::new() }
    }

    fn engine(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Thrown, "EngineError", message)
    }

    /// A timeout by the limit that the script set itself, in place of the one of its caller.
    fn of_own_limit(mut self, limit: Duration) -> Self {
        let limit = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX);
        self.fields.extend([("rule".into(), "timeout_ms".into()), ("limit".into(), limit.into())]);
        self
    }
}

struct Job {
    code: String,
    host: Arc<dyn Host>,
    deadline: Instant,
    time: Duration,
    memory_bytes: usize,
    output_cap: usize,
    spill_dir: PathBuf,
    spill_dir_fd: Option<Arc<OwnedFd>>,
    spill_bytes: u64,
    spill_mask: Option<crate::SpillMaskFactory>,
    store: Store,
    calls: mpsc::Sender<Msg>,
    outstanding: Arc<AtomicUsize>,
    /// Refusal reports queued and not yet handled by the caller.
    refusals: Arc<AtomicUsize>,
    #[cfg(test)]
    after_refusal_wait: Option<RefusalWaitHook>,
    #[cfg(test)]
    in_refusal_wait: Option<RefusalWaitHook>,
}

struct Done {
    output: Collected,
    error: Option<ScriptError>,
    /// The store as the script left it; only meaningful when `error` is `None`.
    store: Option<Store>,
}

/// State shared between the host bridge closures and the driver, all on the script thread.
struct Shared {
    sink: RefCell<Sink>,
    store: RefCell<Store>,
    /// Serialized bytes held by `store` (keys included), kept in step with it.
    store_bytes: Cell<usize>,
    /// Set once the deadline passed. Sticky, so a script cannot recover by catching an error.
    expired: Arc<AtomicBool>,
    /// Set once the caller cancelled. Sticky for the same reason.
    cancelled: Arc<AtomicBool>,
    deadline: Instant,
    time: Duration,
    /// Answers from the host call pool.
    results: mpsc::Receiver<Reply>,
    /// Bytes of replies in flight to this thread; released as each one is taken.
    outstanding: Arc<AtomicUsize>,
    /// Refusal reports queued and not yet handled by the caller.
    refusals: Arc<AtomicUsize>,
    #[cfg(test)]
    after_refusal_wait: Option<RefusalWaitHook>,
    #[cfg(test)]
    in_refusal_wait: Option<RefusalWaitHook>,
    /// Calls started and not yet answered, with the bytes of their arguments.
    pending: RefCell<HashMap<u32, usize>>,
    pending_bytes: Cell<usize>,
    next_id: Cell<u32>,
    /// Set when the runtime failed to allocate inside a promise job; see `track_rejections`.
    memory_exhausted: Cell<bool>,
}

fn entry_bytes(key: &str, value: &Value) -> usize {
    key.len() + value.to_string().len()
}

impl Shared {
    fn timeout(&self) -> ScriptError {
        timeout_error(self.time)
    }

    /// Whether the script must stop, for the deadline or for the cancel flag.
    fn check_stop(&self) -> bool {
        if Instant::now() >= self.deadline {
            self.expired.store(true, Ordering::Relaxed);
        }
        self.cancelled.load(Ordering::Relaxed)
            || self.expired.load(Ordering::Relaxed)
            || self.memory_exhausted.get()
    }

    /// The error for a stopped script. Cancelling wins when both apply.
    fn stopped(&self) -> Option<ScriptError> {
        if self.cancelled.load(Ordering::Relaxed) {
            Some(cancelled())
        } else if self.expired.load(Ordering::Relaxed) {
            Some(self.timeout())
        } else if self.memory_exhausted.get() {
            Some(memory_error())
        } else {
            None
        }
    }

    fn stop_message(&self) -> &'static str {
        if self.cancelled.load(Ordering::Relaxed) {
            "the task was cancelled"
        } else if self.memory_exhausted.get() {
            "memory limit exceeded"
        } else {
            "time limit exceeded"
        }
    }

    /// Registers a call about to be sent; `Err` when the script has too many waiting.
    fn start_call(&self, bytes: usize) -> Result<u32, String> {
        let mut pending = self.pending.borrow_mut();
        let total = self.pending_bytes.get() + bytes;
        if pending.len() >= MAX_PENDING_CALLS {
            return Err(format!(
                "{MAX_PENDING_CALLS} host calls are already waiting for an answer; await some before starting more"
            ));
        }
        if !pending.is_empty() && total > MAX_PENDING_ARG_BYTES {
            return Err(format!(
                "the waiting host calls already hold {} bytes of arguments; await some before starting more",
                self.pending_bytes.get()
            ));
        }
        let id = self.next_id.get();
        self.next_id.set(id.wrapping_add(1));
        pending.insert(id, bytes);
        self.pending_bytes.set(total);
        Ok(id)
    }

    /// Forgets a call whose answer arrived (or that could not be sent).
    fn finish_call(&self, id: u32) {
        if let Some(bytes) = self.pending.borrow_mut().remove(&id) {
            self.pending_bytes.set(self.pending_bytes.get() - bytes);
        }
    }

    /// Waits for the next answer of the host pool. `Err` is the error that ends the script: a
    /// stop (cancel or deadline) seen while waiting, or a pool that is gone.
    fn next_reply(&self) -> Result<Reply, ScriptError> {
        loop {
            if self.check_stop() {
                return Err(self.stopped().unwrap_or_else(|| ScriptError::engine("stopped")));
            }
            let wait = self.deadline.saturating_duration_since(Instant::now()).min(CANCEL_POLL);
            match self.results.recv_timeout(wait) {
                Ok(reply) => {
                    refund_reply(&self.outstanding, charge(&reply.text));
                    self.finish_call(reply.id);
                    // A call that used up the time or saw a cancel must not let the script go on.
                    if self.check_stop() {
                        return Err(self.stopped().unwrap_or_else(|| ScriptError::engine("stopped")));
                    }
                    return Ok(reply);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(ScriptError::engine("the host is not available"))
                }
            }
        }
    }

    /// `store(key, value)` from the script; `None` deletes. The values live in the Rust heap,
    /// outside the runtime's memory limit, so the store has caps of its own.
    fn store_set(&self, key: String, json: Option<String>) -> Result<(), String> {
        let mut store = self.store.borrow_mut();
        let old = store.get(&key).map_or(0, |value| entry_bytes(&key, value));
        let Some(json) = json else {
            store.remove(&key);
            self.store_bytes.set(self.store_bytes.get() - old);
            return Ok(());
        };
        let too_big = |size: usize| {
            format!(
                "store: the value for \"{key}\" is {size} bytes; a value may hold at most {MAX_STORE_VALUE_BYTES} bytes"
            )
        };
        if json.len() > MAX_STORE_VALUE_BYTES {
            return Err(too_big(json.len()));
        }
        let value: Value =
            serde_json::from_str(&json).map_err(|e| format!("store: the value is not valid JSON: {e}"))?;
        let size = value.to_string().len();
        if size > MAX_STORE_VALUE_BYTES {
            return Err(too_big(size));
        }
        let total = self.store_bytes.get() - old + key.len() + size;
        if total > MAX_STORE_BYTES {
            return Err(format!(
                "store: keeping \"{key}\" would take the store to {total} bytes; the store may hold at most {MAX_STORE_BYTES} bytes in total (keys included)"
            ));
        }
        store.insert(key, value);
        self.store_bytes.set(total);
        Ok(())
    }
}

fn execute(job: Job, cancelled: Arc<AtomicBool>, results: mpsc::Receiver<Reply>) -> Done {
    let store_bytes = job.store.iter().map(|(key, value)| entry_bytes(key, value)).sum();
    let shared = Rc::new(Shared {
        sink: RefCell::new(Sink::new(
            job.output_cap,
            job.spill_dir.clone(),
            job.spill_dir_fd.clone(),
            job.spill_bytes,
            job.spill_mask.clone(),
        )),
        store: RefCell::new(job.store.clone()),
        store_bytes: Cell::new(store_bytes),
        expired: Arc::new(AtomicBool::new(false)),
        cancelled,
        deadline: job.deadline,
        time: job.time,
        results,
        outstanding: job.outstanding.clone(),
        refusals: job.refusals.clone(),
        #[cfg(test)]
        after_refusal_wait: job.after_refusal_wait.clone(),
        #[cfg(test)]
        in_refusal_wait: job.in_refusal_wait.clone(),
        pending: RefCell::new(HashMap::new()),
        pending_bytes: Cell::new(0),
        next_id: Cell::new(0),
        memory_exhausted: Cell::new(false),
    });
    let error = run_script(&job, &shared).err().map(|error| {
        let mut sink = shared.sink.borrow_mut();
        let allowance = job.output_cap.saturating_sub(sink.kept_len()).max(ERROR_FLOOR);
        let (error, full) = bounded(error, allowance);
        if let Some(full) = full {
            sink.keep_error(&full.text, full.omitted);
        }
        error
    });
    let output = shared.sink.borrow_mut().finish();
    let store = error.is_none().then(|| std::mem::take(&mut *shared.store.borrow_mut()));
    Done { output, error, store }
}

/// The prelude's helpers, captured before any script code runs.
struct Hooks<'js> {
    /// Text for a value, as `text()` would print it.
    show: Function<'js>,
    /// JSON `{ name, message, stack, fields }` for a thrown value.
    describe: Function<'js>,
    /// Resolves or rejects the promise of a host call from its JSON reply.
    settle: Function<'js>,
}

fn run_script(job: &Job, shared: &Rc<Shared>) -> Result<(), ScriptError> {
    let functions = job.host.functions();
    let hint = format!(
        "Use the host functions: {}",
        functions.iter().map(|f| format!("tools.{f}")).collect::<Vec<_>>().join(", ")
    );
    let runtime = Runtime::new().map_err(|e| from_js_error(None, &e, shared))?;
    runtime.set_memory_limit(job.memory_bytes);
    runtime.set_max_stack_size(JS_STACK_BYTES);
    let flag = shared.clone();
    runtime.set_interrupt_handler(Some(Box::new(move || flag.check_stop())));
    track_rejections(&runtime, shared);
    let denied = NoModules { message: import_note(&hint) };
    runtime.set_loader(denied.clone(), denied.clone());
    let context = Context::full(&runtime).map_err(|e| from_js_error(None, &e, shared))?;
    let result = context.with(|ctx| {
        let hooks = install(&ctx, &job.calls, shared, &functions, &hint)
            .map_err(|e| from_js_error(Some(&ctx), &e, shared))?;
        let main = compile(&ctx, &job.code, &hint, shared)?;
        drive(&ctx, &hooks, main, shared)
    });
    match result {
        // The memory is freed again by the time the script is over, so the failure is only
        // visible while it happens; see `track_rejections`.
        // These are how a failure without a reason looks: a pending main promise, or a script or
        // job that threw `null` (the driver's wording, or the prelude's for the main promise).
        Err(e) if shared.memory_exhausted.get() && is_reasonless(&e.message) => Err(memory_error()),
        result => result.map_err(|e| names::explain(e, &job.code, &functions)),
    }
}

/// What the probe copies into a new buffer: 64 KiB of zeros in the binary's zero-initialized data,
/// so that the probe allocates nothing of its own and costs little where it is run.
static MEMORY_PROBE: [u8; 64 << 10] = [0; 64 << 10];

fn is_reasonless(message: &str) -> bool {
    matches!(
        message,
        NEVER_FINISHED | NON_ERROR | "threw non-Error value: null" | "threw non-Error value: undefined"
    )
}

/// Notices when the runtime runs out of memory inside a promise job. A failed allocation normally
/// becomes an `InternalError` the driver recognizes, but when the error object cannot be built
/// either, QuickJS throws `null` out of the job. The job's arguments are released before Rust
/// sees that exception, so by the end of the job there is room again and neither the rejection
/// nor a later probe shows anything. The only reliable moment is while the exception is pending:
/// the promise hook runs then, and a `null` (or missing) exception is probed there, by trying one
/// allocation of 64 KiB with the exception set aside and put back. A failure sets
/// `memory_exhausted`, which stops the script at the next interrupt check, so the run ends as
/// `Memory` and not by timeout. Once it is set nothing is probed again.
///
/// Best effort, in both directions: a failure that left room before the probe keeps the older
/// error (a pending promise, or a thrown non-Error), and a script that throws `null` on purpose
/// while fewer than 64 KiB are free can be reported as a memory error. The probe uses the
/// engine's own buffer type, not the script-visible `ArrayBuffer` global, so a script cannot run
/// code in it.
fn track_rejections(runtime: &Runtime, shared: &Rc<Shared>) {
    let in_job = shared.clone();
    runtime.set_promise_hook(Some(Box::new(move |ctx, _kind, _promise, _parent| {
        if in_job.memory_exhausted.get() || !ctx.has_exception() {
            return;
        }
        let pending = ctx.catch();
        if pending.is_null() || pending.is_undefined() {
            probe_memory(&ctx, &in_job);
        }
        let _ = ctx.throw(pending);
    })));
    let shared = shared.clone();
    runtime.set_host_promise_rejection_tracker(Some(Box::new(move |ctx, _promise, reason, handled| {
        if !handled && (reason.is_null() || reason.is_undefined()) {
            probe_memory(&ctx, &shared);
        }
    })));
}

/// The name to report for a refused call, and whether it is a function the host knows. A known
/// name is passed on whole; an unknown one is shortened for display and marked, so it can never
/// be taken for a registered function that its start happens to spell.
fn refused_name(name: &str, known: &HashSet<String>) -> (String, bool) {
    if known.contains(name) {
        return (name.to_owned(), true);
    }
    let mut end = name.len().min(MAX_REPORTED_NAME);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    (name[..end].to_owned(), false)
}

/// The message that reports a refused call to the caller.
fn refusal_msg(name: &str, known: &HashSet<String>, message: &str) -> Msg {
    let (name, known) = refused_name(name, known);
    Msg::Refused { name, known, message: message.to_owned() }
}

/// Tries to allocate 64 KiB; a failure sets `memory_exhausted`. An exception pending in `ctx` is
/// kept.
fn probe_memory(ctx: &Ctx<'_>, shared: &Shared) {
    if shared.memory_exhausted.get() {
        return;
    }
    let pending = ctx.has_exception().then(|| ctx.catch());
    if ArrayBuffer::new_copy(ctx.clone(), &MEMORY_PROBE[..]).is_err() {
        let _ = ctx.catch();
        shared.memory_exhausted.set(true);
    }
    if let Some(pending) = pending {
        let _ = ctx.throw(pending);
    }
}

/// Builds the host bridge and evaluates the prelude; returns the prelude's helpers.
fn install<'js>(
    ctx: &Ctx<'js>,
    calls: &mpsc::Sender<Msg>,
    shared: &Rc<Shared>,
    functions: &[String],
    hint: &str,
) -> rquickjs::Result<Hooks<'js>> {
    let native = Object::new(ctx.clone())?;

    let calls = calls.clone();
    let state = shared.clone();
    // The names the host answers to, with the discovery call the prelude makes itself: a refusal
    // for one of these is reported under its own name, never under a shortened one.
    let known: HashSet<String> = functions.iter().cloned().chain([API_FUNCTION.to_owned()]).collect();
    native.set(
        "call",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, name: String, args: String| -> rquickjs::Result<u32> {
                if state.check_stop() {
                    return Err(Exception::throw_message(&ctx, state.stop_message()));
                }
                let bytes = args.len();
                let id = state.start_call(bytes).map_err(|message| {
                    // The caller reports refusals one by one, possibly slowly: wait for it rather
                    // than queue without bound, for as long as the script may run.
                    while state.refusals.load(Ordering::SeqCst) >= MAX_UNREPORTED_REFUSALS {
                        #[cfg(test)]
                        if let Some(hook) = state.in_refusal_wait.clone() {
                            hook(&state);
                        }
                        if state.check_stop() {
                            return Exception::throw_message(&ctx, state.stop_message());
                        }
                        thread::sleep(WAIT_FOR_ROOM);
                    }
                    #[cfg(test)]
                    if let Some(hook) = state.after_refusal_wait.clone() {
                        hook(&state);
                    }
                    // The wait ends when there is room, which is no proof that the run is still on:
                    // a call numbered after the stop would get an event and an audit line.
                    if state.check_stop() {
                        return Exception::throw_message(&ctx, state.stop_message());
                    }
                    let queued = state.refusals.fetch_add(1, Ordering::SeqCst) + 1;
                    #[cfg(test)]
                    PEAK_REFUSALS.fetch_max(queued, Ordering::SeqCst);
                    let _ = queued;
                    if calls.send(refusal_msg(&name, &known, &message)).is_err() {
                        state.refusals.fetch_sub(1, Ordering::SeqCst);
                    }
                    Exception::throw_message(&ctx, &message)
                })?;
                if calls.send(Msg::Call { id, name, args }).is_err() {
                    state.finish_call(id);
                    return Err(Exception::throw_message(&ctx, "the host is not available"));
                }
                Ok(id)
            },
        )?,
    )?;

    let state = shared.clone();
    native.set(
        "out",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, text: String| -> rquickjs::Result<()> {
            let pushed = state.sink.borrow_mut().push(&text);
            pushed.map_err(|message| Exception::throw_message(&ctx, &message))
        })?,
    )?;

    let state = shared.clone();
    native.set(
        "storeGet",
        Function::new(ctx.clone(), move |key: String| -> Option<String> {
            state.store.borrow().get(&key).map(Value::to_string)
        })?,
    )?;

    let state = shared.clone();
    native.set(
        "storeSet",
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, key: String, json: Option<String>| {
            state.store_set(key, json).map_err(|message| Exception::throw_message(&ctx, &message))
        })?,
    )?;

    let options = eval_options(PRELUDE_FILE);
    let factory: Function = ctx.eval_with_options(PRELUDE, options)?;
    let helpers: Object = factory.call((native, functions.to_vec(), hint))?;
    Ok(Hooks {
        show: helpers.get("show")?,
        describe: helpers.get("describe")?,
        settle: helpers.get("settle")?,
    })
}

/// Compiles the script as the body of an async function. The wrapper opens on the script's
/// first line, so reported line numbers are the model's own.
fn compile<'js>(
    ctx: &Ctx<'js>,
    code: &str,
    hint: &str,
    shared: &Shared,
) -> Result<Function<'js>, ScriptError> {
    let options = eval_options(SCRIPT_FILE);
    let wrapped = format!("(async () => {{{code}\n}})");
    ctx.eval_with_options(wrapped, options).map_err(|e| {
        let caught = matches!(e, JsError::Exception).then(|| ctx.catch());
        let mut error = match (shared.stopped(), &caught) {
            (Some(stopped), _) => stopped,
            (None, Some(value)) => describe_value(value),
            (None, None) => from_js_error(Some(ctx), &e, shared),
        };
        if error.kind == ErrorKind::Thrown {
            error.kind = ErrorKind::Syntax;
            if names_an_import(code, shared.deadline, &|| shared.cancelled.load(Ordering::Relaxed)) {
                // Appended, never substituted: a wrong guess then hides nothing.
                error.message = format!("{}. Note: {}", error.message, import_note(hint));
            }
        }
        error
    })
}

fn import_note(hint: &str) -> String {
    format!("`import` is not available: this script is not Node. {hint}")
}

/// The scan gives up, and no note is added, when fewer than this is left before the deadline.
const IMPORT_SCAN_MARGIN: Duration = Duration::from_millis(50);
/// Characters between looks at the clock. Counted in characters passed, not lexer steps: a
/// comment, string or template is one step however long it is.
const IMPORT_SCAN_POLL: usize = 1024;

/// The clock of one scan. Once it has said "out of time" it says so for good.
struct ScanClock<'a> {
    out_of_time: &'a mut dyn FnMut() -> bool,
    next_look: usize,
    gave_up: bool,
}

impl ScanClock<'_> {
    /// Reads the clock now.
    fn expired(&mut self) -> bool {
        self.gave_up = self.gave_up || (self.out_of_time)();
        self.gave_up
    }

    /// Reads the clock if the scan has passed `IMPORT_SCAN_POLL` characters since the last look.
    fn expired_at(&mut self, position: usize) -> bool {
        if position >= self.next_look && !self.gave_up {
            self.next_look = position + IMPORT_SCAN_POLL;
            return self.expired();
        }
        self.gave_up
    }
}

/// Whether `code` has an `import` keyword that is code: a standalone word, not a property
/// (`x.import`), followed by what an import starts with (`{`, `*`, a name, a quote or `(`).
/// A best-effort lexer skips comments, strings and templates; regex literals are not told
/// apart, so they are lexed as code, which at worst gives a harmless extra note or misses one.
fn names_an_import(code: &str, deadline: Instant, cancelled: &dyn Fn() -> bool) -> bool {
    // The note is a courtesy: with the deadline this close, or once the task is cancelled, the
    // original error is reported at once.
    let give_up = deadline.checked_sub(IMPORT_SCAN_MARGIN).unwrap_or(deadline);
    names_an_import_until(code, &mut || cancelled() || Instant::now() >= give_up)
}

/// [`names_an_import`] with the clock as a function: `out_of_time` says the scan must give up.
/// It is read at the start, every `IMPORT_SCAN_POLL` characters (also inside a long comment,
/// string or template) and once more before a match is reported, so a `true` never comes from a
/// scan that ran past the margin.
fn names_an_import_until(code: &str, out_of_time: &mut dyn FnMut() -> bool) -> bool {
    let mut clock = ScanClock { out_of_time, next_look: IMPORT_SCAN_POLL, gave_up: false };
    if clock.expired() {
        return false;
    }
    let Some(chars) = collect_chars(code, &mut clock) else { return false };
    names_an_import_in(&chars, &mut clock)
}

/// The characters of `code`, reading the clock as it goes; `None` when it ran out.
fn collect_chars(code: &str, clock: &mut ScanClock<'_>) -> Option<Vec<char>> {
    let mut chars = Vec::new();
    for (n, c) in code.chars().enumerate() {
        if clock.expired_at(n) {
            return None;
        }
        chars.push(c);
    }
    // Positions in the text count from the start again.
    clock.next_look = IMPORT_SCAN_POLL;
    Some(chars)
}

/// The lexical scan proper, over characters that are already collected.
fn names_an_import_in(chars: &[char], clock: &mut ScanClock<'_>) -> bool {
    let mut i = if chars.starts_with(&['#', '!']) { skip_line(chars, 0, clock) } else { 0 };
    let mut previous = None;
    // Open `{` count of each template substitution being lexed.
    let mut substitutions: Vec<u32> = Vec::new();
    while i < chars.len() {
        if clock.expired_at(i) {
            return false;
        }
        let c = chars[i];
        match c {
            '/' if chars.get(i + 1) == Some(&'/') => i = skip_line(chars, i, clock),
            '/' if chars.get(i + 1) == Some(&'*') => i = skip_block_comment(chars, i, clock),
            '\'' | '"' => {
                i = skip_string(chars, i, clock);
                previous = Some(c);
            }
            '`' => {
                i = template_text(chars, i + 1, &mut substitutions, clock);
                previous = Some(c);
            }
            '{' => {
                if let Some(open) = substitutions.last_mut() {
                    *open += 1;
                }
                previous = Some(c);
                i += 1;
            }
            '}' => {
                match substitutions.last_mut() {
                    Some(0) => {
                        substitutions.pop();
                        i = template_text(chars, i + 1, &mut substitutions, clock);
                        previous = Some('`');
                        continue;
                    }
                    Some(open) => *open -= 1,
                    None => {}
                }
                previous = Some(c);
                i += 1;
            }
            _ if is_name_start(c) => {
                let end = name_end(chars, i, clock);
                if previous != Some('.')
                    && chars[i..end].iter().copied().eq("import".chars())
                    && import_head_follows(chars, end, clock)
                {
                    return !clock.expired();
                }
                previous = Some(chars[end - 1]);
                i = end;
            }
            _ => {
                if !c.is_whitespace() {
                    previous = Some(c);
                }
                i += 1;
            }
        }
    }
    false
}

fn is_name_start(c: char) -> bool {
    c.is_alphabetic() || matches!(c, '_' | '$')
}

fn is_name_part(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '$')
}

fn is_line_end(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

// The skip functions return the end of the text when the clock runs out inside it: the caller's
// next look at the clock then ends the scan.

/// Index of the line end that closes the comment starting at `from` (or the end).
fn skip_line(chars: &[char], from: usize, clock: &mut ScanClock<'_>) -> usize {
    let mut start = from;
    while start < chars.len() {
        let end = chars.len().min(start + IMPORT_SCAN_POLL);
        if let Some(n) = chars[start..end].iter().position(|c| is_line_end(*c)) {
            return start + n;
        }
        start = end;
        if clock.expired_at(start) {
            break;
        }
    }
    chars.len()
}

/// Index after the block comment starting at `from` (or the end).
fn skip_block_comment(chars: &[char], from: usize, clock: &mut ScanClock<'_>) -> usize {
    let mut start = from + 2;
    while start < chars.len() {
        // One character past the piece, so a `*/` across the boundary is found.
        let end = chars.len().min(start + IMPORT_SCAN_POLL);
        let seen = chars.len().min(end + 1);
        if let Some(n) = chars[start..seen].windows(2).position(|w| w == ['*', '/']) {
            return start + n + 2;
        }
        start = end;
        if clock.expired_at(start) {
            break;
        }
    }
    chars.len()
}

/// Index after the string opened at `from`; an unescaped line end also closes it, so a stray
/// quote cannot swallow the rest of the script.
fn skip_string(chars: &[char], from: usize, clock: &mut ScanClock<'_>) -> usize {
    let quote = chars[from];
    let mut i = from + 1;
    while let Some(&c) = chars.get(i) {
        if clock.expired_at(i) {
            break;
        }
        match c {
            '\\' => i += 2,
            _ if c == quote => return i + 1,
            _ if is_line_end(c) => return i,
            _ => i += 1,
        }
    }
    chars.len()
}

/// Index after the template text starting at `from`: past the closing backtick, or past a `${`
/// (recorded in `substitutions`, the code inside is lexed by the caller).
fn template_text(
    chars: &[char],
    from: usize,
    substitutions: &mut Vec<u32>,
    clock: &mut ScanClock<'_>,
) -> usize {
    let mut i = from;
    while let Some(&c) = chars.get(i) {
        if clock.expired_at(i) {
            break;
        }
        match c {
            '\\' => i += 2,
            '`' => return i + 1,
            '$' if chars.get(i + 1) == Some(&'{') => {
                substitutions.push(0);
                return i + 2;
            }
            _ => i += 1,
        }
    }
    chars.len()
}

/// Index after the name starting at `from` (the end of the text when the clock runs out).
fn name_end(chars: &[char], from: usize, clock: &mut ScanClock<'_>) -> usize {
    let mut start = from;
    while start < chars.len() {
        let end = chars.len().min(start + IMPORT_SCAN_POLL);
        if let Some(n) = chars[start..end].iter().position(|c| !is_name_part(*c)) {
            return start + n;
        }
        start = end;
        if clock.expired_at(start) {
            break;
        }
    }
    chars.len()
}

/// Whether what follows an `import` word at `from` (after whitespace and comments) can start
/// an import: `{`, `*`, a name, a quote or `(`.
fn import_head_follows(chars: &[char], from: usize, clock: &mut ScanClock<'_>) -> bool {
    let mut i = from;
    while let Some(&c) = chars.get(i) {
        if clock.expired_at(i) {
            return false;
        }
        if c.is_whitespace() {
            i += 1;
        } else if c == '/' && chars.get(i + 1) == Some(&'/') {
            i = skip_line(chars, i, clock);
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i = skip_block_comment(chars, i, clock);
        } else {
            return is_name_start(c) || matches!(c, '{' | '*' | '\'' | '"' | '(');
        }
    }
    false
}

/// Runs the script and the job queue until its promise settles, the script is stopped, or
/// nothing is left to run. While host calls are in flight it waits for their answers and
/// settles the matching promises, so calls started together overlap.
///
/// The verdict is the promise's own state, read natively: nothing the script can replace
/// (`Promise.prototype.then`, `JSON`, `Function.prototype.call`, ...) takes part in it. The
/// prelude's helpers only supply the description of a failure or the text of the return
/// value, and when they misbehave the outcome stays a failure.
///
/// A script that finished well still waits for the calls it never awaited (their answers are
/// dropped, no script code runs for them); one that failed returns at once and the caller
/// tells those calls to stop.
fn drive<'js>(
    ctx: &Ctx<'js>,
    hooks: &Hooks<'js>,
    main: Function<'js>,
    shared: &Shared,
) -> Result<(), ScriptError> {
    let promise: Promise = main.call(()).map_err(|e| from_js_error(Some(ctx), &e, shared))?;
    loop {
        // The interrupt handler stops a job that runs too long, so draining cannot run past the deadline.
        let drained = ctx.drain_jobs();
        if let Some(stopped) = shared.stopped() {
            return Err(stopped);
        }
        if let Err(e) = drained {
            return Err(match e.into_value(ctx) {
                Ok(value) => {
                    // A job that threw `null` may have failed to allocate; see `track_rejections`.
                    if value.is_null() || value.is_undefined() {
                        probe_memory(ctx, shared);
                    }
                    describe_value(&value)
                }
                Err(e) => from_js_error(Some(ctx), &e, shared),
            });
        }
        if promise.result::<JsValue>().is_some() || shared.pending.borrow().is_empty() {
            break;
        }
        let Reply { id, text } = shared.next_reply()?;
        if let Err(e) = hooks.settle.call::<_, ()>((id, text)) {
            return Err(from_js_error(Some(ctx), &e, shared));
        }
    }
    verdict(ctx, hooks, &promise, shared)?;
    while !shared.pending.borrow().is_empty() {
        shared.next_reply()?;
    }
    Ok(())
}

fn verdict<'js>(
    ctx: &Ctx<'js>,
    hooks: &Hooks<'js>,
    promise: &Promise<'js>,
    shared: &Shared,
) -> Result<(), ScriptError> {
    match promise.result::<JsValue>() {
        Some(Ok(value)) => {
            if value.is_undefined() {
                return Ok(());
            }
            let shown = hooks.show.call::<_, String>((value,));
            if let Some(stopped) = shared.stopped() {
                return Err(stopped);
            }
            match shown {
                Ok(text) => shared.sink.borrow_mut().push(&text).map_err(ScriptError::engine),
                Err(e) => Err(from_js_error(Some(ctx), &e, shared)),
            }
        }
        Some(Err(_)) => {
            let thrown = ctx.catch();
            let error = describe_thrown(ctx, hooks, &thrown, shared);
            Err(shared.stopped().unwrap_or(error))
        }
        None => Err(ScriptError::new(ErrorKind::Thrown, "Error", NEVER_FINISHED)),
    }
}

/// Describes what the script threw through the prelude, falling back to reading the value
/// directly when the prelude's answer is unusable.
fn describe_thrown<'js>(
    ctx: &Ctx<'js>,
    hooks: &Hooks<'js>,
    thrown: &JsValue<'js>,
    shared: &Shared,
) -> ScriptError {
    let described = hooks
        .describe
        .call::<_, String>((thrown.clone(),))
        .ok()
        .and_then(|json| serde_json::from_str::<Value>(&json).ok())
        .filter(|error| error.get("name").is_some_and(Value::is_string) && error.get("message").is_some());
    match described {
        Some(error) => script_error(&error),
        None => {
            // The prelude failing to describe a `null` can be a failed allocation; see `track_rejections`.
            if thrown.is_null() || thrown.is_undefined() {
                probe_memory(ctx, shared);
            }
            describe_value(thrown)
        }
    }
}

/// Converts the prelude's `describe` output into a [`ScriptError`].
fn script_error(error: &Value) -> ScriptError {
    let text = |key: &str| error.get(key).and_then(Value::as_str).unwrap_or_default().to_owned();
    let (name, message) = (text("name"), text("message"));
    if is_out_of_memory(&name, &message) {
        return memory_error();
    }
    let fields = error.get("fields").and_then(Value::as_object).cloned().unwrap_or_default();
    ScriptError { kind: ErrorKind::Thrown, name, message, line: line_from_stack(&text("stack")), fields }
}

const NON_ERROR: &str = "threw a non-Error value";

const NEVER_FINISHED: &str =
    "the script never finished: its promise is still pending and nothing is left to run";

fn memory_error() -> ScriptError {
    ScriptError::new(ErrorKind::Memory, "MemoryLimit", "the script exceeded the memory limit")
}

fn is_out_of_memory(name: &str, message: &str) -> bool {
    name == "InternalError" && message.contains("out of memory")
}

/// Line of the first stack frame inside the script, if any.
fn line_from_stack(stack: &str) -> Option<u32> {
    let marker = format!("{SCRIPT_FILE}:");
    stack.lines().find_map(|frame| {
        let after = &frame[frame.find(&marker)? + marker.len()..];
        let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
        digits.parse().ok()
    })
}

fn describe_value(value: &JsValue<'_>) -> ScriptError {
    let Some(object) = value.as_object() else {
        return ScriptError::new(ErrorKind::Thrown, "Error", NON_ERROR);
    };
    let get = |key: &str| object.get::<_, Option<String>>(key).ok().flatten().unwrap_or_default();
    let (name, message) = (get("name"), get("message"));
    if is_out_of_memory(&name, &message) {
        return memory_error();
    }
    let mut error = ScriptError::new(ErrorKind::Thrown, &name, message);
    error.line = line_from_stack(&get("stack"));
    error
}

/// Maps a QuickJS failure outside the script's own promise to a script error.
fn from_js_error(ctx: Option<&Ctx<'_>>, error: &JsError, shared: &Shared) -> ScriptError {
    if let Some(stopped) = shared.stopped() {
        return stopped;
    }
    match error {
        JsError::Allocation => memory_error(),
        JsError::Exception => match ctx {
            Some(ctx) => {
                let thrown = ctx.catch();
                if thrown.is_null() || thrown.is_undefined() {
                    probe_memory(ctx, shared);
                }
                describe_value(&thrown)
            }
            None => ScriptError::engine("the script engine failed to start"),
        },
        other => ScriptError::engine(other.to_string()),
    }
}

fn format_duration(duration: Duration) -> String {
    if duration.as_millis() < 1000 {
        format!("{}ms", duration.as_millis())
    } else {
        format!("{:.1}s", duration.as_secs_f64())
    }
}

/// Module loader that refuses everything with the Node-habit message.
#[derive(Clone)]
struct NoModules {
    message: String,
}

impl rquickjs::loader::Resolver for NoModules {
    fn resolve<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        _base: &str,
        _name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        Err(Exception::throw_message(ctx, &self.message))
    }
}

impl rquickjs::loader::Loader for NoModules {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        _name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, Declared>> {
        Err(Exception::throw_message(ctx, &self.message))
    }
}

fn eval_options(filename: &str) -> EvalOptions {
    let mut options = EvalOptions::default();
    options.filename = Some(filename.into());
    // Scripts are sloppy-mode function bodies, as models write them.
    options.strict = false;
    options
}

#[cfg(test)]
mod tests {
    mod reply_budget;
    use super::*;

    #[test]
    fn the_import_scan_gives_up_when_the_deadline_is_near() {
        let code = "import fs from 'fs';";
        let far = Instant::now() + Duration::from_secs(60);
        assert!(names_an_import(code, far, &|| false));
        assert!(!names_an_import(code, far, &|| true));
        assert!(!names_an_import(code, Instant::now(), &|| false));
        assert!(!names_an_import(code, Instant::now() + Duration::from_millis(20), &|| false));
        // A long script is abandoned part way, not scanned to the end.
        let long = format!("{}import fs from 'fs';", "x;".repeat(1 << 20));
        let near = Instant::now() + IMPORT_SCAN_MARGIN + Duration::from_millis(30);
        let began = Instant::now();
        while Instant::now() < near - IMPORT_SCAN_MARGIN {}
        assert!(!names_an_import(&long, near, &|| false));
        assert!(began.elapsed() < Duration::from_secs(1));
    }

    struct Plain;

    impl Host for Plain {
        fn functions(&self) -> Vec<String> {
            vec!["echo".into()]
        }

        fn call(
            &self,
            _function: &str,
            args: Value,
            _ctx: &CallContext<'_>,
        ) -> Result<Value, crate::HostError> {
            Ok(args)
        }
    }

    fn limits() -> Limits {
        Limits {
            memory_bytes: 64 << 20,
            time: Duration::from_secs(60),
            output_bytes: 4096,
            spill_dir: std::env::temp_dir(),
            spill_dir_fd: None,
            spill_bytes: 0,
            spill_mask: None,
            concurrent_calls: 4,
            max_reply_bytes: 1 << 20,
            max_pending_reply_bytes: 1 << 20,
        }
    }

    /// The worker spawn fails for the first call. That call fails with an error of its own, the
    /// reply accounting stays exact, and the next call runs normally.
    #[test]
    fn a_failed_worker_spawn_leaves_the_reply_accounting_exact() {
        FAIL_SPAWNS.with(|left| left.set(1));
        let outcome = QuickJs.run(
            "try { await tools.echo({ n: 1 }); text('accepted'); } catch (e) { text(e.message); }
             text((await tools.echo({ n: 2 })).n);",
            Arc::new(Plain),
            // A budget of one byte: a wrapped counter would hold the second call back forever.
            &Limits { max_pending_reply_bytes: 1, time: Duration::from_secs(30), ..limits() },
            &mut Store::new(),
            &AtomicBool::new(false),
        );
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(outcome.output, "cannot start a host call thread: injected spawn failure\n2");
    }

    struct Counting {
        completed: AtomicUsize,
    }

    impl Host for Counting {
        fn functions(&self) -> Vec<String> {
            vec!["big".into()]
        }

        fn call(
            &self,
            _function: &str,
            _args: Value,
            _ctx: &CallContext<'_>,
        ) -> Result<Value, crate::HostError> {
            self.completed.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "s": "x".repeat(1000) }))
        }
    }

    /// Drives the pool directly with nobody taking replies, so the state it stalls in does not
    /// depend on scheduling: it can only stall at the budget, and then continues as replies are taken.
    #[test]
    fn workers_stall_at_the_reply_budget_and_go_on_when_replies_are_taken() {
        const CALLS: u32 = 40;
        const WORKERS: usize = 4;
        const BUDGET_REPLIES: usize = 3;
        let host = Counting { completed: AtomicUsize::new(0) };
        let (tasks, queue) = mpsc::channel::<Task>();
        let queue = Mutex::new(queue);
        for id in 0..CALLS {
            tasks
                .send(Task {
                    id,
                    seq: None,
                    numbering_failed: false,
                    spawn_error: None,
                    name: "big".into(),
                    args: HALTED_REPLY.into(),
                })
                .unwrap();
        }
        let (answers, replies) = mpsc::channel::<Reply>();
        let (active, outstanding) = (AtomicUsize::new(CALLS as usize), AtomicUsize::new(0));
        let (cancel, stop) = (AtomicBool::new(false), AtomicBool::new(false));
        let one = serve(
            &host,
            "big",
            Value::Null,
            (Instant::now() + Duration::from_secs(60), &cancel, &stop),
            None,
            4096,
            usize::MAX,
        )
        .len();
        host.completed.store(0, Ordering::SeqCst);
        let pool = Pool {
            queue: &queue,
            active: &active,
            outstanding: &outstanding,
            host: &host,
            deadline: Instant::now() + Duration::from_secs(300),
            cancel: &cancel,
            stop: &stop,
            output_cap: 4096,
            max_reply: 1 << 20,
            max_pending_replies: one * BUDGET_REPLIES,
        };
        thread::scope(|scope| {
            for _ in 0..WORKERS {
                let answers = answers.clone();
                scope.spawn(move || pool.work(&answers));
            }
            // Wait until the budget is reached; the workers cannot get past it by themselves.
            while outstanding.load(Ordering::SeqCst) < one * BUDGET_REPLIES {
                thread::yield_now();
            }
            // Calls that passed the check before the budget filled can still finish: at most one per
            // other worker. Anything beyond that would mean the check is missing.
            let bound = BUDGET_REPLIES + WORKERS - 1;
            for _ in 0..1000 {
                assert!(host.completed.load(Ordering::SeqCst) <= bound, "past the budget");
                thread::yield_now();
            }
            // Taking replies lets all the calls through.
            let mut taken = 0;
            while taken < CALLS {
                let reply = replies.recv_timeout(Duration::from_secs(60)).expect("a reply");
                refund_reply(&outstanding, charge(&reply.text));
                taken += 1;
            }
            drop(tasks);
            assert_eq!(host.completed.load(Ordering::SeqCst), CALLS as usize);
        });
        assert_eq!(outstanding.load(Ordering::SeqCst), 0);
    }

    /// Parsing the arguments is where a cancel or the deadline can arrive between the first check
    /// and the host call; the injected parse makes it arrive there every time.
    #[test]
    fn a_cancel_or_deadline_during_argument_parsing_stops_the_call_before_the_host() {
        for deadline_passes in [false, true] {
            let host = Counting { completed: AtomicUsize::new(0) };
            let (_tasks, queue) = mpsc::channel::<Task>();
            let queue = Mutex::new(queue);
            let (active, outstanding) = (AtomicUsize::new(0), AtomicUsize::new(0));
            let (cancel, stop) = (AtomicBool::new(false), AtomicBool::new(false));
            // Long enough that the call is still before it when the parse starts.
            let deadline = Instant::now() + Duration::from_millis(300);
            let parsed = AtomicBool::new(false);
            let pool = Pool {
                queue: &queue,
                active: &active,
                outstanding: &outstanding,
                host: &host,
                deadline,
                cancel: &cancel,
                stop: &stop,
                output_cap: 4096,
                max_reply: 1 << 20,
                max_pending_replies: 1 << 20,
            };
            let text = pool.dispatch_with("big", "{}", None, |_| {
                parsed.store(true, Ordering::SeqCst);
                if deadline_passes {
                    while Instant::now() < deadline {
                        std::hint::spin_loop();
                    }
                } else {
                    cancel.store(true, Ordering::SeqCst);
                }
                Value::Null
            });
            assert!(parsed.load(Ordering::SeqCst), "the call never reached the argument parser");
            assert_eq!(text, "{}");
            assert_eq!(host.completed.load(Ordering::SeqCst), 0, "the host was entered");
        }
    }

    #[test]
    fn a_reply_that_cannot_be_delivered_is_not_left_charged() {
        let outstanding = AtomicUsize::new(0);
        let (answers, replies) = mpsc::channel::<Reply>();
        drop(replies);
        send_reply(&outstanding, &answers, Reply { id: 0, text: "x".repeat(10) });
        assert_eq!(outstanding.load(Ordering::SeqCst), 0);
    }

    /// Every spawn fails, so the calling thread answers each call itself. Its replies must wait
    /// for room like a worker's: with a one-byte budget and one worker the documented bound is a
    /// single reply of at most `max_reply_bytes`.
    #[test]
    fn failure_replies_wait_for_room_like_any_other_reply() {
        const CAP: usize = 512;
        FAIL_SPAWNS.with(|left| left.set(16));
        PEAK_OUTSTANDING.with(|peak| peak.set(0));
        let outcome = QuickJs.run(
            "const all = await Promise.allSettled(Array.from({ length: 16 }, (_, n) => tools.echo({ n })));
             text(all.filter((r) => r.status === 'rejected').length);",
            Arc::new(Plain),
            &Limits {
                concurrent_calls: 1,
                max_reply_bytes: CAP,
                max_pending_reply_bytes: 1,
                time: Duration::from_secs(30),
                ..limits()
            },
            &mut Store::new(),
            &AtomicBool::new(false),
        );
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(outcome.output, "16");
        let peak = PEAK_OUTSTANDING.with(Cell::get);
        assert!(peak > 0 && peak <= CAP, "{peak} reply bytes were outstanding at once; the bound is {CAP}");
    }

    #[test]
    fn a_fallback_error_fits_the_reply_cap() {
        for cap in [MIN_REPLY_BYTES, 300, 1024] {
            for message in [String::new(), "x".repeat(10_000), "\"\\\n\u{1}é".repeat(500), "€".repeat(3000)]
            {
                let text = failure_reply(&message, cap);
                assert!(text.len() <= cap, "{} > {cap}", text.len());
                let parsed: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(parsed["ok"], false);
            }
        }
        // The cap in force is never below the floor, so the envelope always fits.
        assert!(failure_reply("", MIN_REPLY_BYTES).len() < MIN_REPLY_BYTES);
    }

    #[test]
    fn an_oversized_reply_under_a_tiny_cap_becomes_a_bounded_error() {
        let outcome = QuickJs.run(
            "try { await tools.big({}); text('no error'); } catch (e) { text(e.message); }",
            Arc::new(Counting { completed: AtomicUsize::new(0) }),
            &Limits { max_reply_bytes: 64, time: Duration::from_secs(30), ..limits() },
            &mut Store::new(),
            &AtomicBool::new(false),
        );
        assert!(outcome.ok, "{outcome:?}");
        assert!(outcome.output.starts_with("the reply of `big` is "), "{}", outcome.output);
        assert!(outcome.output.len() <= MIN_REPLY_BYTES, "{}", outcome.output);
    }
    /// The documented bound must hold however many calls are skipped after a halt: 256 calls of
    /// 2 bytes would pass a 512-byte bound if they were charged.
    #[test]
    fn skipped_calls_do_not_count_against_the_reply_bound() {
        let host = Plain;
        let (_tasks, queue) = mpsc::channel::<Task>();
        let queue = Mutex::new(queue);
        let (active, outstanding) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let (cancel, stop) = (AtomicBool::new(false), AtomicBool::new(true));
        let pool = Pool {
            queue: &queue,
            active: &active,
            outstanding: &outstanding,
            host: &host,
            deadline: Instant::now() + Duration::from_secs(60),
            cancel: &cancel,
            stop: &stop,
            output_cap: 4096,
            max_reply: 512,
            max_pending_replies: 1,
        };
        let (answers, replies) = mpsc::channel::<Reply>();
        let mut peak = 0;
        for id in 0..256 {
            let text = pool.dispatch("echo", "{}", None);
            send_reply(&outstanding, &answers, Reply { id, text });
            peak = peak.max(outstanding.load(Ordering::SeqCst));
        }
        assert_eq!(peak, 0, "skipped calls were charged");
        for reply in replies.try_iter() {
            refund_reply(&outstanding, charge(&reply.text));
        }
        assert_eq!(outstanding.load(Ordering::SeqCst), 0);
    }

    /// With the run halted, nothing may make a worker-less call's answer wait for room or grow:
    /// each answer is the 2-byte empty reply, however full the budget is.
    #[test]
    fn a_halted_run_answers_unstarted_calls_with_the_empty_reply() {
        let host = Plain;
        let (_tasks, queue) = mpsc::channel::<Task>();
        let queue = Mutex::new(queue);
        let (active, outstanding) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let (cancel, stop) = (AtomicBool::new(false), AtomicBool::new(true));
        let pool = Pool {
            queue: &queue,
            active: &active,
            outstanding: &outstanding,
            host: &host,
            deadline: Instant::now() + Duration::from_secs(60),
            cancel: &cancel,
            stop: &stop,
            output_cap: 4096,
            max_reply: 512,
            max_pending_replies: 1,
        };
        let (answers, replies) = mpsc::channel::<Reply>();
        // A budget that is already full must not hold the answer back either.
        outstanding.store(1, Ordering::SeqCst);
        for id in 0..16 {
            pool.send_fallback(&answers, id, "cannot start a host call thread: x");
        }
        let texts: Vec<String> = replies.try_iter().map(|r| r.text).collect();
        assert_eq!(texts, vec!["{}".to_owned(); 16]);
        assert_eq!(outstanding.load(Ordering::SeqCst), 1);
    }

    /// A clock that says "in time" for the first `calls` readings and "out of time" from then on.
    fn clock_running_out_after(calls: usize) -> impl FnMut() -> bool {
        let mut readings = 0;
        move || {
            readings += 1;
            readings > calls
        }
    }

    /// Long comments, strings and templates are skipped in one go: the clock must still be read
    /// while they are, or a scan that starts in time ends past the margin.
    #[test]
    fn the_import_scan_reads_the_clock_inside_long_comments_strings_and_templates() {
        let filler = "a".repeat(1 << 20);
        let shapes = [
            format!("/*{filler}*/ import fs from 'fs';"),
            format!("//{filler}\nimport fs from 'fs';"),
            format!("'{filler}'; import fs from 'fs';"),
            format!("\"{filler}\"; import fs from 'fs';"),
            format!("`{filler}`; import fs from 'fs';"),
            format!("`${{ 1 }}{filler}`; import fs from 'fs';"),
            format!("{filler} import fs from 'fs';"),
        ];
        let polls = (1usize << 20) / IMPORT_SCAN_POLL;
        for code in &shapes {
            // A clock that never runs out finds the import after the long token.
            assert!(names_an_import_until(code, &mut || false), "{}", &code[..12]);
            // The characters are collected first, so only the lexical pass is looked at: it must
            // read the clock inside the token, not just before and after it.
            let (_, scanning) = readings_of(code);
            assert!(scanning >= polls - 1, "{scanning} readings in the lexical pass over {}", &code[..12]);
            let chars: Vec<char> = code.chars().collect();
            let mut clock = ScanClock {
                out_of_time: &mut clock_running_out_after(2),
                next_look: IMPORT_SCAN_POLL,
                gave_up: false,
            };
            assert!(!names_an_import_in(&chars, &mut clock), "{}", &code[..12]);
        }
    }

    /// Readings of a clock that never runs out: of collecting the characters, and of the lexical
    /// scan over them, counted apart so that one cannot make up for the other.
    fn readings_of(code: &str) -> (usize, usize) {
        let (mut collecting, mut scanning) = (0, 0);
        let mut collected = None;
        {
            let mut clock = ScanClock {
                out_of_time: &mut || {
                    collecting += 1;
                    false
                },
                next_look: IMPORT_SCAN_POLL,
                gave_up: false,
            };
            collected = collected.or(collect_chars(code, &mut clock));
        }
        let chars = collected.expect("a clock that never runs out");
        let mut clock = ScanClock {
            out_of_time: &mut || {
                scanning += 1;
                false
            },
            next_look: IMPORT_SCAN_POLL,
            gave_up: false,
        };
        names_an_import_in(&chars, &mut clock);
        (collecting, scanning)
    }

    /// One long name, one long run of white space and plain long text: the collection and the
    /// lexical scan each read the clock about once per `IMPORT_SCAN_POLL` characters.
    #[test]
    fn the_import_scan_reads_the_clock_through_long_names_and_white_space() {
        let polls = (1usize << 20) / IMPORT_SCAN_POLL;
        for code in [
            "a".repeat(1 << 20),
            format!("import{}x", " ".repeat(1 << 20)),
            format!("import{}x", "\n".repeat(1 << 20)),
            " ".repeat(1 << 20),
        ] {
            let (collecting, scanning) = readings_of(&code);
            assert!(collecting >= polls - 1, "{collecting} readings collecting {} bytes", code.len());
            assert!(scanning >= polls - 1, "{scanning} readings scanning {} bytes", code.len());
        }
    }

    #[test]
    fn the_import_scan_looks_at_the_clock_again_before_it_reports_a_match() {
        let code = "import fs from 'fs';";
        assert!(names_an_import_until(code, &mut clock_running_out_after(usize::MAX)));
        // The only reading after the start is the one before the answer.
        assert!(!names_an_import_until(code, &mut clock_running_out_after(1)));
        // A match found by `import_head_follows` past a long comment is checked too.
        let code = format!("import /*{}*/ fs", "a".repeat(1 << 20));
        assert!(!names_an_import_until(&code, &mut clock_running_out_after(1)));
    }

    /// Reports one refused call slowly: the callback goes on until the held call has seen the stop.
    /// The run is over for the script long before the reporting ends, and a call still running
    /// must already be told to stop.
    struct SlowRefusal {
        refusals: AtomicUsize,
        wrote: AtomicBool,
        /// `hold` began, and saw the stop before it would have written.
        entered: AtomicBool,
        saw_stop: AtomicBool,
        /// The first report was still going when the held call saw the stop.
        report_outlived_the_stop: AtomicBool,
    }

    /// The most any wait in this test lasts; only a missing signal ends one.
    const SLOW_REFUSAL_CAP: Duration = Duration::from_secs(5);

    impl Host for SlowRefusal {
        fn functions(&self) -> Vec<String> {
            vec!["hold".into(), "read".into(), "entered".into()]
        }

        fn call(
            &self,
            function: &str,
            _args: Value,
            ctx: &CallContext<'_>,
        ) -> Result<Value, crate::HostError> {
            let cap = Instant::now() + SLOW_REFUSAL_CAP;
            match function {
                // The script goes on only once the held call is running, so the stop cannot skip it.
                "entered" => {
                    while !self.entered.load(Ordering::SeqCst) && Instant::now() < cap {
                        thread::sleep(Duration::from_millis(1));
                    }
                }
                "hold" => {
                    self.entered.store(true, Ordering::SeqCst);
                    // The side effect comes after the wait, like a write behind a lock or a budget
                    // check. The wait ends with the stop; the cap only keeps a missing stop from
                    // hanging the test.
                    while !ctx.is_cancelled() && Instant::now() < cap {
                        thread::sleep(Duration::from_millis(1));
                    }
                    if ctx.is_cancelled() {
                        self.saw_stop.store(true, Ordering::SeqCst);
                        return Err(crate::HostError::new("not started"));
                    }
                    self.wrote.store(true, Ordering::SeqCst);
                }
                _ => {}
            }
            Ok(Value::Null)
        }

        fn call_refused(&self, _function: &str, _seq: Option<u64>, _reason: &str, _ctx: &CallContext<'_>) {
            if self.refusals.fetch_add(1, Ordering::SeqCst) == 0 {
                // Slow: not over until the held call has seen the stop.
                let cap = Instant::now() + SLOW_REFUSAL_CAP;
                while !self.saw_stop.load(Ordering::SeqCst) && Instant::now() < cap {
                    thread::sleep(Duration::from_millis(1));
                }
                self.report_outlived_the_stop.store(self.saw_stop.load(Ordering::SeqCst), Ordering::SeqCst);
            }
        }
    }

    #[test]
    fn a_script_error_stops_running_calls_before_the_slow_report_of_a_refused_call_is_over() {
        let host = Arc::new(SlowRefusal {
            refusals: AtomicUsize::new(0),
            wrote: AtomicBool::new(false),
            entered: AtomicBool::new(false),
            saw_stop: AtomicBool::new(false),
            report_outlived_the_stop: AtomicBool::new(false),
        });
        let outcome = QuickJs.run(
            "tools.hold({});
             await tools.entered({});
             for (let i = 0; i < MAX + 10; i++) { try { tools.read({}); } catch (e) { break; } }
             throw new Error('boom');"
                .replace("MAX", &MAX_PENDING_CALLS.to_string())
                .as_str(),
            host.clone(),
            &limits(),
            &mut Store::new(),
            &AtomicBool::new(false),
        );
        assert_eq!(outcome.error.map(|e| e.kind), Some(ErrorKind::Thrown));
        assert!(host.refusals.load(Ordering::SeqCst) >= 1, "no call was refused");
        // The call was running when the script ended, and was told so while the report was slow.
        assert!(host.entered.load(Ordering::SeqCst), "the held call never started");
        assert!(host.saw_stop.load(Ordering::SeqCst), "the held call did not see the stop");
        assert!(host.report_outlived_the_stop.load(Ordering::SeqCst), "the report was over before the stop");
        assert!(!host.wrote.load(Ordering::SeqCst), "a call started its side effect after the script ended");
    }

    /// Reports refusals only after the test lets it, and counts them; `hold` waits for the same.
    struct GatedRefusals {
        open: AtomicBool,
        reports: AtomicUsize,
    }

    impl Host for GatedRefusals {
        fn functions(&self) -> Vec<String> {
            vec!["hold".into(), "read".into()]
        }

        fn call(
            &self,
            function: &str,
            _args: Value,
            _ctx: &CallContext<'_>,
        ) -> Result<Value, crate::HostError> {
            while function == "hold" && !self.open.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(2));
            }
            Ok(Value::Null)
        }

        fn call_refused(&self, _function: &str, _seq: Option<u64>, _reason: &str, _ctx: &CallContext<'_>) {
            while !self.open.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(2));
            }
            self.reports.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Refusal reports wait in a bounded queue: a script that goes on calling while the host is
    /// slow to report is held back, and still every refusal is reported once the host catches up.
    #[test]
    fn refusal_reports_are_bounded_while_the_host_is_slow_and_none_is_lost() {
        const REFUSALS: usize = 5000;
        let host = Arc::new(GatedRefusals { open: AtomicBool::new(false), reports: AtomicUsize::new(0) });
        let code = "for (let i = 0; i < MAX; i++) tools.hold({});
             for (let i = 0; i < N; i++) { try { tools.read({}); } catch (e) {} }
             return 'done';"
            .replace("MAX", &MAX_PENDING_CALLS.to_string())
            .replace('N', &REFUSALS.to_string());
        let runner = {
            let host = host.clone();
            thread::spawn(move || {
                QuickJs.run(&code, host, &limits(), &mut Store::new(), &AtomicBool::new(false))
            })
        };
        // The script runs into the bound while nothing is reported.
        thread::sleep(Duration::from_millis(300));
        assert_eq!(host.reports.load(Ordering::SeqCst), 0);
        host.open.store(true, Ordering::SeqCst);
        let outcome = runner.join().unwrap();
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(host.reports.load(Ordering::SeqCst), REFUSALS);
        let peak = PEAK_REFUSALS.load(Ordering::SeqCst);
        assert!((1..=256).contains(&peak), "{peak} reports were queued at once");
    }

    /// A host that records what is reported, and whose `hold` calls and reports can be held back
    /// until the test lets them go. `hold` also notes when it was told to stop.
    struct Rec {
        open: AtomicBool,
        block_reports: bool,
        long: String,
        reports: Mutex<Vec<(String, bool, Option<u64>)>>,
        stopped_at: Mutex<Option<Instant>>,
        numbers: AtomicUsize,
    }

    impl Rec {
        fn new(block_reports: bool) -> Arc<Self> {
            Arc::new(Self {
                open: AtomicBool::new(!block_reports),
                block_reports,
                long: "a".repeat(302),
                reports: Mutex::new(Vec::new()),
                stopped_at: Mutex::new(None),
                numbers: AtomicUsize::new(0),
            })
        }

        fn reported(&self) -> usize {
            self.reports.lock().unwrap().len()
        }
    }

    impl Host for Rec {
        fn functions(&self) -> Vec<String> {
            vec!["hold".into(), "read".into(), "echo".into(), self.long.clone()]
        }

        fn call(
            &self,
            function: &str,
            args: Value,
            ctx: &CallContext<'_>,
        ) -> Result<Value, crate::HostError> {
            if function == "hold" {
                while !self.open.load(Ordering::SeqCst) && !ctx.is_cancelled() {
                    thread::sleep(Duration::from_millis(1));
                }
                if ctx.is_cancelled() {
                    self.stopped_at.lock().unwrap().get_or_insert_with(Instant::now);
                }
                return Ok(Value::Null);
            }
            Ok(args)
        }

        fn call_number(&self) -> Option<u64> {
            Some(self.numbers.fetch_add(1, Ordering::SeqCst) as u64 + 1)
        }

        fn call_refused(&self, function: &str, seq: Option<u64>, _reason: &str, _ctx: &CallContext<'_>) {
            while self.block_reports && !self.open.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(1));
            }
            self.reports.lock().unwrap().push((function.to_owned(), true, seq));
        }

        fn call_refused_unknown(
            &self,
            display: &str,
            seq: Option<u64>,
            _reason: &str,
            _ctx: &CallContext<'_>,
        ) {
            self.reports.lock().unwrap().push((display.to_owned(), false, seq));
        }
    }

    /// A script that fills its pending calls with `hold`s and then goes on calling, in a loop it
    /// cannot leave by itself.
    fn refusing_script(rounds: usize) -> String {
        "for (let i = 0; i < MAX; i++) tools.hold({});
         for (let i = 0; i < N; i++) { try { tools.read({}); } catch (e) {} }
         text('done');"
            .replace("MAX", &MAX_PENDING_CALLS.to_string())
            .replace('N', &rounds.to_string())
    }

    /// One round of the blocked-report test. False when the script did not reach the blocked state
    /// in time to make the check meaningful (a deadline that passes first says nothing about a
    /// blocked report); the caller then tries again with more time.
    fn blocked_report_round(by_cancel: bool, time: Duration) -> bool {
        let host = Rec::new(true);
        let cancel = Arc::new(AtomicBool::new(false));
        let runner = {
            let (host, cancel) = (host.clone(), cancel.clone());
            thread::spawn(move || {
                QuickJs.run(
                    &refusing_script(5000),
                    host,
                    &Limits { time, ..limits() },
                    &mut Store::new(),
                    &cancel,
                )
            })
        };
        // The report queue fills up and the script waits for room.
        let began = Instant::now();
        let patience = if by_cancel { Duration::from_secs(20) } else { time / 2 };
        while host.numbers.load(Ordering::SeqCst) < MAX_PENDING_CALLS + MAX_UNREPORTED_REFUSALS {
            if began.elapsed() > patience {
                assert!(!by_cancel, "the script never filled the queue");
                cancel.store(true, Ordering::SeqCst);
                host.open.store(true, Ordering::SeqCst);
                runner.join().unwrap();
                return false;
            }
            thread::sleep(Duration::from_millis(1));
        }
        // From here on the stop comes from the flag, or from a deadline still to pass.
        if by_cancel {
            cancel.store(true, Ordering::SeqCst);
        }
        // The held calls hear the stop while not one report has been made.
        let waited = Instant::now();
        while host.stopped_at.lock().unwrap().is_none() {
            assert!(
                waited.elapsed() < Duration::from_secs(5) + time.min(Duration::from_secs(20)),
                "by_cancel={by_cancel}: the stop did not reach the script while a report was blocked"
            );
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(host.reported(), 0, "by_cancel={by_cancel}");
        host.open.store(true, Ordering::SeqCst);
        let outcome = runner.join().unwrap();
        let kind = outcome.error.as_ref().map(|e| e.kind);
        let expected = if by_cancel { ErrorKind::Cancelled } else { ErrorKind::Timeout };
        assert_eq!(kind, Some(expected), "by_cancel={by_cancel}: {outcome:?}");
        assert!(!outcome.output.contains("done"), "by_cancel={by_cancel}: the script ran to its end");
        // What was numbered and queued is reported once the host lets go: each exactly once.
        let reports = host.reports.lock().unwrap();
        let mut seqs: Vec<u64> = reports.iter().filter_map(|r| r.2).collect();
        let queued = seqs.len();
        seqs.sort_unstable();
        seqs.dedup();
        assert_eq!(seqs.len(), queued, "a refusal was reported twice");
        assert_eq!(queued, host.numbers.load(Ordering::SeqCst) - MAX_PENDING_CALLS);
        true
    }

    /// With its reports stuck in a host callback, the script is still stopped by the cancel flag and
    /// by the deadline: the calls it was running are told so while the callback is blocked, the
    /// script never reaches its end, and only then does the host let the reports go.
    #[test]
    fn a_blocked_refusal_report_does_not_hold_back_cancel_or_the_deadline() {
        assert!(blocked_report_round(true, Duration::from_secs(60)));
        // The deadline only means something once the blocked state is reached before it.
        let reached =
            [1, 4, 16].into_iter().any(|secs| blocked_report_round(false, Duration::from_secs(secs)));
        assert!(reached, "the script never reached the blocked state before any deadline tried");
    }

    /// Fallback replies waiting for room in the reply budget must not stop the refusals from being
    /// reported, nor the script from waiting for them: every call is answered and every refusal
    /// reported. (A caller that waits for reply room while the script waits for report room is a
    /// circular wait.)
    #[test]
    fn replies_waiting_for_room_do_not_block_the_reports_of_refusals() {
        let host = Rec::new(false);
        FAIL_SPAWNS.with(|left| left.set(2));
        let began = Instant::now();
        let outcome = QuickJs.run(
            "const all = await Promise.allSettled(
                 Array.from({ length: MAX + 257 }, (_, n) => tools.echo({ n })));
             text(all.filter((r) => r.status === 'rejected').length);"
                .replace("MAX", &MAX_PENDING_CALLS.to_string())
                .as_str(),
            host.clone(),
            &Limits { max_pending_reply_bytes: 96, time: Duration::from_secs(30), ..limits() },
            &mut Store::new(),
            &AtomicBool::new(false),
        );
        assert!(outcome.ok, "{outcome:?}");
        assert!(began.elapsed() < Duration::from_secs(10), "{:?}", began.elapsed());
        // The first spawn failures answer two calls with an error; 257 more are refused.
        assert_eq!(host.reported(), 257);
        assert_eq!(outcome.output, "259");
    }

    /// A refused call to a function whose name is longer than the display limit is reported under
    /// its own name, as call number 1,025.
    #[test]
    fn a_refused_call_to_a_long_function_name_is_reported_whole() {
        let host = Rec::new(false);
        let long = host.long.clone();
        let outcome = QuickJs.run(
            "for (let i = 0; i < MAX; i++) tools.hold({});
             try { tools.LONG({}); } catch (e) { text(e.message.slice(0, 12)); }
             "
            .replace("MAX", &MAX_PENDING_CALLS.to_string())
            .replace("LONG", &long)
            .as_str(),
            host.clone(),
            &limits(),
            &mut Store::new(),
            &AtomicBool::new(false),
        );
        // The holds end with the script; the refusal was reported.
        assert!(outcome.ok || outcome.error.is_some(), "{outcome:?}");
        let reports = host.reports.lock().unwrap();
        assert_eq!(reports.as_slice(), [(long, true, Some(MAX_PENDING_CALLS as u64 + 1))]);
    }

    /// An unknown name is shortened and marked: it is never taken for a registered function whose
    /// name its start spells.
    #[test]
    fn an_unknown_name_is_never_reported_as_a_known_function() {
        let registered = "b".repeat(MAX_REPORTED_NAME);
        let known: HashSet<String> = [registered.clone(), "a".repeat(302)].into_iter().collect();
        let lookalike = format!("{registered}{}", "c".repeat(46));
        assert_eq!(refused_name(&lookalike, &known), (registered.clone(), false));
        assert_eq!(refused_name(&registered, &known), (registered.clone(), true));
        let long = "a".repeat(302);
        assert_eq!(refused_name(&long, &known), (long, true));
        // The message the script thread sends carries the same answer.
        let Msg::Refused { name, known: is_known, .. } = refusal_msg(&lookalike, &known, "m") else {
            panic!("not a refusal")
        };
        assert_eq!((name, is_known), (registered.clone(), false));
    }

    /// A report callback that waits is told when the run is over, as a host call is: `run` returns
    /// once every callback has, and a callback that obeys the stop is not what keeps it waiting.
    struct Cooperative {
        entered: AtomicBool,
        saw_stop: AtomicBool,
    }

    /// Longest any wait of `Cooperative` goes on without the stop; only a missing stop ends one.
    const COOPERATIVE_CAP: Duration = Duration::from_secs(10);

    impl Host for Cooperative {
        fn functions(&self) -> Vec<String> {
            vec!["hold".into(), "read".into()]
        }

        fn call(
            &self,
            function: &str,
            _args: Value,
            ctx: &CallContext<'_>,
        ) -> Result<Value, crate::HostError> {
            if function == "hold" {
                let cap = Instant::now() + COOPERATIVE_CAP;
                while !ctx.is_cancelled() && Instant::now() < cap {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            Ok(Value::Null)
        }

        fn call_refused(&self, _function: &str, _seq: Option<u64>, _reason: &str, ctx: &CallContext<'_>) {
            self.entered.store(true, Ordering::SeqCst);
            let cap = Instant::now() + COOPERATIVE_CAP;
            while !ctx.is_cancelled() && Instant::now() < cap {
                thread::sleep(Duration::from_millis(1));
            }
            if ctx.is_cancelled() {
                self.saw_stop.store(true, Ordering::SeqCst);
            }
        }
    }

    #[test]
    fn a_report_callback_that_waits_for_the_stop_lets_run_return_once_it_is_stopped() {
        let host =
            Arc::new(Cooperative { entered: AtomicBool::new(false), saw_stop: AtomicBool::new(false) });
        let cancel = Arc::new(AtomicBool::new(false));
        let runner = {
            let (host, cancel) = (host.clone(), cancel.clone());
            thread::spawn(move || {
                QuickJs.run(&refusing_script(5000), host, &limits(), &mut Store::new(), &cancel)
            })
        };
        let began = Instant::now();
        while !host.entered.load(Ordering::SeqCst) {
            assert!(began.elapsed() < Duration::from_secs(20), "no call was refused");
            thread::sleep(Duration::from_millis(1));
        }
        let cancelled_at = Instant::now();
        cancel.store(true, Ordering::SeqCst);
        let outcome = runner.join().unwrap();
        assert!(cancelled_at.elapsed() < Duration::from_secs(5), "run waited {:?}", cancelled_at.elapsed());
        assert_eq!(outcome.error.map(|e| e.kind), Some(ErrorKind::Cancelled));
        assert!(host.saw_stop.load(Ordering::SeqCst), "the callback was not told to stop");
    }

    /// Holds calls until the stop, and its reports until the test opens the gate.
    struct Gate {
        open: Arc<AtomicBool>,
        numbers: AtomicUsize,
        reports: Mutex<Vec<u64>>,
    }

    impl Host for Gate {
        fn functions(&self) -> Vec<String> {
            vec!["hold".into(), "read".into()]
        }

        fn call(
            &self,
            function: &str,
            _args: Value,
            ctx: &CallContext<'_>,
        ) -> Result<Value, crate::HostError> {
            if function == "hold" {
                let cap = Instant::now() + COOPERATIVE_CAP;
                // Only the relayed flag ends it: no worker looks at the caller's flag meanwhile, so the relay
                // is the coordinator's and the reporter's alone.
                while !ctx.stop.is_some_and(|stop| stop.load(Ordering::SeqCst)) && Instant::now() < cap {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            Ok(Value::Null)
        }

        fn call_number(&self) -> Option<u64> {
            Some(self.numbers.fetch_add(1, Ordering::SeqCst) as u64 + 1)
        }

        fn call_refused(&self, _function: &str, seq: Option<u64>, _reason: &str, ctx: &CallContext<'_>) {
            let cap = Instant::now() + COOPERATIVE_CAP;
            while !self.open.load(Ordering::SeqCst) && !ctx.is_cancelled() && Instant::now() < cap {
                thread::sleep(Duration::from_millis(1));
            }
            self.reports.lock().unwrap().extend(seq);
        }
    }

    /// Runs the refusing script against a `Gate` until the script is inside the wait for room in
    /// the report queue (signalled from the wait itself, not guessed from the call counter), then
    /// lets `stop_it` act. Returns the outcome and the host.
    fn gated_wait_round(
        forced_after_wait: bool,
        stop_it: impl FnOnce(&AtomicBool, &AtomicBool),
    ) -> (Outcome, Arc<Gate>) {
        let open = Arc::new(AtomicBool::new(false));
        let host =
            Arc::new(Gate { open: open.clone(), numbers: AtomicUsize::new(0), reports: Mutex::new(vec![]) });
        let cancel = Arc::new(AtomicBool::new(false));
        let waiting = Arc::new(AtomicBool::new(false));
        let runner = {
            let (host, cancel, open, waiting) = (host.clone(), cancel.clone(), open.clone(), waiting.clone());
            thread::spawn(move || {
                let hook_cancel = cancel.clone();
                let fired = AtomicBool::new(false);
                let hook_open = open.clone();
                IN_REFUSAL_WAIT.with(|hook| {
                    *hook.borrow_mut() =
                        Some(Arc::new(move |_: &Shared| waiting.store(true, Ordering::SeqCst)));
                });
                if forced_after_wait {
                    AFTER_REFUSAL_WAIT.with(|hook| {
                        *hook.borrow_mut() = Some(Arc::new(move |shared: &Shared| {
                            // Only once the host let the reports go: the wait is over, so room is
                            // there. The cancel flag is set now and the script waits for it to arrive.
                            if hook_open.load(Ordering::SeqCst) && !fired.swap(true, Ordering::SeqCst) {
                                hook_cancel.store(true, Ordering::SeqCst);
                                while !shared.check_stop() {
                                    thread::yield_now();
                                }
                            }
                        }));
                    });
                }
                QuickJs.run(&refusing_script(5000), host, &limits(), &mut Store::new(), &cancel)
            })
        };
        let began = Instant::now();
        while !waiting.load(Ordering::SeqCst) {
            assert!(began.elapsed() < Duration::from_secs(20), "the script never waited for room");
            thread::sleep(Duration::from_millis(1));
        }
        stop_it(&cancel, &open);
        (runner.join().unwrap(), host)
    }

    /// The wait for room in the report queue ends when the reporter frees a slot, and the run may
    /// have been stopped in the same instant. A call that waited gets the stop error and no number,
    /// whatever the order: the stop is forced here between the end of the wait and the check, with
    /// no timing involved.
    #[test]
    fn a_refusal_that_waited_for_room_is_not_numbered_when_the_run_was_stopped_meanwhile() {
        let (outcome, host) = gated_wait_round(true, |_cancel, open| open.store(true, Ordering::SeqCst));
        assert_eq!(outcome.error.map(|e| e.kind), Some(ErrorKind::Cancelled));
        let last = (MAX_PENDING_CALLS + MAX_UNREPORTED_REFUSALS) as u64;
        assert_eq!(host.numbers.load(Ordering::SeqCst) as u64, last, "a refusal was numbered after the stop");
        assert_eq!(host.reports.lock().unwrap().iter().max(), Some(&last));
    }

    /// The reporter sees a cancel at once and its callback returns; the script reads the relayed
    /// flag. The slot may not be freed before the script can see the stop, or the call waiting for
    /// it is numbered after the cancel.
    #[test]
    fn a_cancel_is_on_the_scripts_flag_before_the_reporter_frees_the_slot_it_waits_for() {
        for round in 0..8 {
            let (outcome, host) =
                gated_wait_round(false, |cancel, _open| cancel.store(true, Ordering::SeqCst));
            assert_eq!(outcome.error.map(|e| e.kind), Some(ErrorKind::Cancelled), "round {round}");
            let last = (MAX_PENDING_CALLS + MAX_UNREPORTED_REFUSALS) as u64;
            assert_eq!(
                host.numbers.load(Ordering::SeqCst) as u64,
                last,
                "round {round}: a refusal was numbered after the cancel"
            );
        }
    }

    /// Panics when numbering the call it is told to, and records what is reported.
    struct PanicsOnNumber {
        at: usize,
        numbers: AtomicUsize,
        reports: Mutex<Vec<Option<u64>>>,
    }

    impl Host for PanicsOnNumber {
        fn functions(&self) -> Vec<String> {
            vec!["hold".into(), "read".into()]
        }

        fn call(
            &self,
            function: &str,
            _args: Value,
            ctx: &CallContext<'_>,
        ) -> Result<Value, crate::HostError> {
            if function == "hold" {
                let cap = Instant::now() + COOPERATIVE_CAP;
                while !ctx.is_cancelled() && Instant::now() < cap {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            Ok(Value::Null)
        }

        fn call_number(&self) -> Option<u64> {
            let n = self.numbers.fetch_add(1, Ordering::SeqCst) + 1;
            assert!(n != self.at, "numbering failed on purpose");
            Some(n as u64)
        }

        fn call_refused(&self, _function: &str, seq: Option<u64>, _reason: &str, _ctx: &CallContext<'_>) {
            self.reports.lock().unwrap().push(seq);
        }
    }

    /// Every refusal the script got has exactly one callback, also when numbering it panicked.
    #[test]
    fn a_refusal_whose_numbering_panics_is_still_reported_once_without_a_number() {
        let host = Arc::new(PanicsOnNumber {
            at: MAX_PENDING_CALLS + 1,
            numbers: AtomicUsize::new(0),
            reports: Mutex::new(vec![]),
        });
        // The held calls end with the time limit; what matters is what was reported by then.
        QuickJs.run(
            "for (let i = 0; i < MAX; i++) tools.hold({});
             for (let i = 0; i < 2; i++) { try { tools.read({}); } catch (e) {} }"
                .replace("MAX", &MAX_PENDING_CALLS.to_string())
                .as_str(),
            host.clone(),
            &Limits { time: Duration::from_secs(2), ..limits() },
            &mut Store::new(),
            &AtomicBool::new(false),
        );
        assert_eq!(*host.reports.lock().unwrap(), vec![None, Some(MAX_PENDING_CALLS as u64 + 2)]);
    }

    /// A refusal reaches the callback made for its kind of name: unknown names never go to the one
    /// for functions the host has.
    #[test]
    fn a_report_goes_to_the_callback_for_its_kind_of_name() {
        let host = Rec::new(false);
        let cancel = AtomicBool::new(false);
        let ctx = CallContext::new(Instant::now() + Duration::from_secs(60), &cancel);
        for known in [true, false] {
            let report = Report { function: "read".into(), known, seq: Some(7), message: "m".into() };
            report_refusal(&*host, &report, &ctx);
        }
        assert_eq!(
            *host.reports.lock().unwrap(),
            vec![("read".to_owned(), true, Some(7)), ("read".to_owned(), false, Some(7))]
        );
    }

    /// Releases the held calls when the script asks, and counts them.
    struct Hold {
        released: AtomicBool,
    }

    impl Host for Hold {
        fn functions(&self) -> Vec<String> {
            vec!["echo".into(), "hold".into(), "release".into()]
        }

        fn call(
            &self,
            function: &str,
            args: Value,
            ctx: &CallContext<'_>,
        ) -> Result<Value, crate::HostError> {
            match function {
                "hold" => {
                    let cap = Instant::now() + COOPERATIVE_CAP;
                    while !self.released.load(Ordering::SeqCst) && !ctx.is_cancelled() && Instant::now() < cap
                    {
                        thread::sleep(Duration::from_millis(1));
                    }
                }
                "release" => self.released.store(true, Ordering::SeqCst),
                _ => {}
            }
            Ok(args)
        }
    }

    /// Calls that found no thread are answered by the first worker there is, ahead of later calls,
    /// and not after them: here the script waits for those answers before it lets the held calls
    /// go, and the budget lets only one answer through at a time.
    #[test]
    fn a_call_that_found_no_thread_is_not_kept_waiting_by_calls_started_after_it() {
        FAIL_SPAWNS.with(|left| left.set(2));
        let began = Instant::now();
        let outcome = QuickJs.run(
            "const first = tools.echo({});
             const second = tools.echo({});
             const held = Array.from({ length: 4 }, () => tools.hold({}));
             const failed = [];
             for (const p of [first, second]) failed.push(await p.then(() => 'ok', () => 'failed'));
             await tools.release({});
             await Promise.all(held);
             text(failed.join(','));",
            Arc::new(Hold { released: AtomicBool::new(false) }),
            &Limits {
                time: Duration::from_secs(8),
                concurrent_calls: 5,
                max_pending_reply_bytes: 96,
                ..limits()
            },
            &mut Store::new(),
            &AtomicBool::new(false),
        );
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(outcome.output, "failed,failed");
        assert!(began.elapsed() < Duration::from_secs(6), "{:?}", began.elapsed());
    }

    #[test]
    fn a_refusal_reporter_that_cannot_start_is_an_error_of_the_run_not_a_panic() {
        FAIL_REPORTER.with(|fail| fail.set(true));
        let outcome =
            QuickJs.run("return 42;", Arc::new(Plain), &limits(), &mut Store::new(), &AtomicBool::new(false));
        assert!(!outcome.ok, "{outcome:?}");
        let message = outcome.error.map(|e| e.message).unwrap_or_default();
        assert!(message.contains("refusal reporter"), "{message}");
    }

    /// Echoes a value that nearly fills a reply, slowly enough that a worker is in flight while the
    /// calling thread decides about a fallback reply.
    struct Slow;

    impl Host for Slow {
        fn functions(&self) -> Vec<String> {
            vec!["echo".into()]
        }

        fn call(&self, _f: &str, _args: Value, _ctx: &CallContext<'_>) -> Result<Value, crate::HostError> {
            thread::sleep(Duration::from_millis(3));
            Ok(Value::String("x".repeat(150)))
        }
    }

    /// Fallback replies and a worker's replies share one budget: with one worker and a one-byte
    /// budget the documented worst case is one reply of at most `max_reply_bytes`, however the
    /// calling thread's fallback replies interleave with the worker.
    #[test]
    fn fallback_and_worker_replies_never_exceed_the_documented_budget_together() {
        const CAP: usize = 256;
        for round in 0..30 {
            FAIL_SPAWNS.with(|left| left.set(2));
            let outcome = QuickJs.run(
                "const all = await Promise.allSettled(Array.from({ length: 3 }, (_, n) => tools.echo({ n })));
                 await tools.echo({ late: true });
                 text(all.length);",
                Arc::new(Slow),
                &Limits {
                    concurrent_calls: 1,
                    max_reply_bytes: CAP,
                    max_pending_reply_bytes: 1,
                    time: Duration::from_secs(30),
                    ..limits()
                },
                &mut Store::new(),
                &AtomicBool::new(false),
            );
            assert!(outcome.ok, "round {round}: {outcome:?}");
            let peak = PEAK_OUTSTANDING.with(Cell::get);
            assert!(
                peak > 0 && peak <= CAP,
                "round {round}: {peak} reply bytes were outstanding; the bound is {CAP}"
            );
        }
    }

    /// Panics in the callbacks that report on calls; `echo` itself is fine.
    struct PanickingReports {
        ran: AtomicUsize,
        reports: AtomicUsize,
        number: bool,
    }

    impl Host for PanickingReports {
        fn functions(&self) -> Vec<String> {
            vec!["echo".into()]
        }

        fn call(
            &self,
            _function: &str,
            args: Value,
            _ctx: &CallContext<'_>,
        ) -> Result<Value, crate::HostError> {
            self.ran.fetch_add(1, Ordering::SeqCst);
            Ok(args)
        }

        fn call_number(&self) -> Option<u64> {
            assert!(!self.number, "call_number panics");
            None
        }

        fn call_refused(&self, _function: &str, _seq: Option<u64>, _reason: &str, _ctx: &CallContext<'_>) {
            self.reports.fetch_add(1, Ordering::SeqCst);
            panic!("call_refused panics");
        }
    }

    #[test]
    fn a_host_that_panics_in_call_number_fails_that_call_and_not_the_run() {
        let host = Arc::new(PanickingReports {
            ran: AtomicUsize::new(0),
            reports: AtomicUsize::new(0),
            number: true,
        });
        let outcome = QuickJs.run(
            "try { await tools.echo({}); text('accepted'); } catch (e) { text(e.message); }",
            host.clone(),
            &limits(),
            &mut Store::new(),
            &AtomicBool::new(false),
        );
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(outcome.output, "host function `echo` panicked");
        assert_eq!(host.ran.load(Ordering::SeqCst), 0, "a call ran without its number");
    }

    /// Numbers calls but panics on the second; `hold` takes a while, `echo` does not.
    struct SecondNumberPanics {
        numbered: AtomicUsize,
    }

    impl Host for SecondNumberPanics {
        fn functions(&self) -> Vec<String> {
            vec!["hold".into(), "echo".into()]
        }

        fn call(
            &self,
            function: &str,
            _args: Value,
            _ctx: &CallContext<'_>,
        ) -> Result<Value, crate::HostError> {
            if function == "hold" {
                thread::sleep(Duration::from_millis(300));
            }
            Ok(json!({ "s": "x".repeat(100) }))
        }

        fn call_number(&self) -> Option<u64> {
            let n = self.numbered.fetch_add(1, Ordering::SeqCst);
            assert_ne!(n, 1, "call_number panics");
            Some(n as u64)
        }
    }

    /// The reply budget is one byte, so one reply is in flight at a time. The synthetic failure
    /// of the second call is a reply like any other: it waits behind the held call's reply and is
    /// not sent past the budget by the thread that manages the pool.
    #[test]
    fn the_failure_of_a_panicking_call_number_waits_for_the_reply_budget_like_any_reply() {
        let host = Arc::new(SecondNumberPanics { numbered: AtomicUsize::new(0) });
        let limits = Limits {
            concurrent_calls: 1,
            max_pending_reply_bytes: 1,
            max_reply_bytes: 256,
            time: Duration::from_secs(30),
            ..limits()
        };
        let outcome = QuickJs.run(
            "const order = [];
             const a = tools.hold({}).then(() => order.push('hold'));
             const b = tools.echo({}).catch(e => order.push(e.message));
             await Promise.all([a, b]);
             text(order.join('|'));",
            host,
            &limits,
            &mut Store::new(),
            &AtomicBool::new(false),
        );
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(outcome.output, "hold|host function `echo` panicked");
    }

    #[test]
    fn a_host_that_panics_in_call_refused_does_not_end_the_run() {
        let host = Arc::new(PanickingReports {
            ran: AtomicUsize::new(0),
            reports: AtomicUsize::new(0),
            number: false,
        });
        let code = format!(
            "for (let i = 0; i < {}; i++) {{ tools.echo({{}}).catch(() => {{}}); }}
             text('done');",
            MAX_PENDING_CALLS + 10
        );
        let outcome = QuickJs.run(&code, host.clone(), &limits(), &mut Store::new(), &AtomicBool::new(false));
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(outcome.output, "done");
        assert_eq!(host.reports.load(Ordering::SeqCst), 10, "every refusal was reported to the host");
    }
}
