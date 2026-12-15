//! QuickJS backend (via `rquickjs`).

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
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
    Context, Ctx, Error as JsError, Exception, Function, Module, Object, Promise, Runtime, Value as JsValue,
};
use serde_json::{json, Map, Value};

use crate::bound::{self, ERROR_FLOOR};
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
        let job = Job {
            code: parsed.code,
            deadline,
            time,
            memory_bytes: limits.memory_bytes,
            output_cap,
            spill_dir: limits.spill_dir.clone(),
            spill_bytes: limits.spill_bytes,
            store: store.clone(),
            host: host.clone(),
            calls: calls.clone(),
            outstanding: outstanding.clone(),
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
            let relay = stop.clone();
            let spawned = thread::Builder::new()
                .name("ader-quickjs".into())
                .stack_size(THREAD_STACK_BYTES)
                .spawn_scoped(scope, move || {
                    // Tells the loop below that the script thread ended, also when it panicked.
                    let _finished = Finished(calls);
                    execute(job, relay, results)
                })
                .map_err(|e| format!("cannot start the script thread: {e}"))?;
            let mut workers = 0usize;
            loop {
                if cancel.load(Ordering::SeqCst) {
                    stop.store(true, Ordering::SeqCst);
                }
                match requests.recv_timeout(CANCEL_POLL) {
                    Ok(Msg::Call { id, name, args }) => {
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
                                Ok(_) => workers += 1,
                                // Without a single worker nobody would answer this call.
                                Err(e) if workers == 0 => {
                                    active.fetch_sub(1, Ordering::SeqCst);
                                    let message = format!("cannot start a host call thread: {e}");
                                    pool.answer_without_worker(&answers, id, &message, || {
                                        spawned.is_finished()
                                    });
                                    continue;
                                }
                                Err(_) => {}
                            }
                        }
                        let _ = tasks.send(Task { id, name, args });
                    }
                    Ok(Msg::Finished) | Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {}
                }
            }
            // Calls still running see the flag; closing the queue lets idle workers return, and
            // the scope joins every one of them before `run` returns.
            stop.store(true, Ordering::SeqCst);
            drop(tasks);
            spawned.join().map_err(|p| format!("the script thread died: {}", panic_text(&*p)))
        });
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
    Finished,
}

/// A host call waiting for a pool worker.
struct Task {
    id: u32,
    name: String,
    args: String,
}

/// The JSON answer to call `id`, sent back to the script thread.
struct Reply {
    id: u32,
    text: String,
}

/// Sends [`Msg::Finished`] when dropped, so the caller notices the script thread ending, even by a panic.
struct Finished(mpsc::Sender<Msg>);

impl Drop for Finished {
    fn drop(&mut self) {
        let _ = self.0.send(Msg::Finished);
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
            self.wait_for_room();
            let task = self.queue.lock().unwrap_or_else(PoisonError::into_inner).recv();
            let Ok(Task { id, name, args }) = task else { return };
            let text = self.dispatch(&name, &args);
            self.active.fetch_sub(1, Ordering::SeqCst);
            send_reply(self.outstanding, answers, Reply { id, text });
        }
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
            thread::sleep(WAIT_FOR_ROOM);
        }
    }

    /// Answers a call no worker can take. The caller thread is the only worker there is, so
    /// its reply takes the same turn at the reply budget a worker's would. Once the run is
    /// halted the script is over, so the reply is the empty one skipped calls get, not an error
    /// that would be charged past the budget.
    fn answer_without_worker(
        &self,
        answers: &mpsc::Sender<Reply>,
        id: u32,
        message: &str,
        script_over: impl Fn() -> bool,
    ) {
        while self.outstanding.load(Ordering::SeqCst) >= self.max_pending_replies
            && !self.halted()
            && !script_over()
        {
            thread::sleep(WAIT_FOR_ROOM);
        }
        let text =
            if self.halted() { HALTED_REPLY.to_owned() } else { failure_reply(message, self.max_reply) };
        send_reply(self.outstanding, answers, Reply { id, text });
    }

    /// Runs one call unless the run is halted, and checks again once it returns, so a cancel
    /// or deadline that came during the call reaches the script thread before the reply does.
    fn dispatch(&self, name: &str, args: &str) -> String {
        self.dispatch_with(name, args, |text| serde_json::from_str(text).unwrap_or(Value::Null))
    }

    fn dispatch_with(&self, name: &str, args: &str, parse: impl FnOnce(&str) -> Value) -> String {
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
    #[cfg(test)]
    PEAK_OUTSTANDING.with(|peak| peak.set(peak.get().max(held)));
    let _ = held;
    if answers.send(reply).is_err() {
        refund_reply(outstanding, bytes);
    }
}

fn refund_reply(outstanding: &AtomicUsize, bytes: usize) {
    let refunded = outstanding.try_update(Ordering::SeqCst, Ordering::SeqCst, |held| held.checked_sub(bytes));
    debug_assert!(refunded.is_ok(), "reply accounting went below zero");
}

// Makes the next worker spawn of this thread fail, in unit tests.
#[cfg(test)]
thread_local! {
    static FAIL_SPAWNS: Cell<usize> = const { Cell::new(0) };
    // The most reply bytes this thread's `send_reply` calls left outstanding.
    static PEAK_OUTSTANDING: Cell<usize> = const { Cell::new(0) };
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
    error_cap: usize,
    max_reply: usize,
) -> String {
    let (deadline, cancel, stop) = flags;
    let ctx = CallContext { deadline, cancel, stop: Some(stop) };
    let result = catch_unwind(AssertUnwindSafe(|| host.call(name, args, &ctx)));
    let reply = match result {
        Ok(Ok(value)) => json!({ "ok": true, "value": value }),
        Ok(Err(e)) => {
            let e = bound::bound(&e.name, &e.message, &e.fields, error_cap.max(ERROR_FLOOR));
            json!({ "ok": false, "name": e.name, "message": e.message, "fields": e.fields })
        }
        Err(p) => json!({
            "ok": false,
            "name": "Error",
            "message": format!("host function `{name}` panicked: {}", panic_text(&*p)),
            "fields": {},
        }),
    };
    let text = reply.to_string();
    if text.len() > max_reply {
        return failure_reply(
            &format!(
                "the reply of `{name}` is {} bytes; a host reply may hold at most {max_reply} bytes",
                text.len()
            ),
            max_reply,
        );
    }
    text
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

fn panic_text(payload: &(dyn Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".into())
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
}

struct Job {
    code: String,
    host: Arc<dyn Host>,
    deadline: Instant,
    time: Duration,
    memory_bytes: usize,
    output_cap: usize,
    spill_dir: PathBuf,
    spill_bytes: u64,
    store: Store,
    calls: mpsc::Sender<Msg>,
    outstanding: Arc<AtomicUsize>,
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
    /// Calls started and not yet answered, with the bytes of their arguments.
    pending: RefCell<HashMap<u32, usize>>,
    pending_bytes: Cell<usize>,
    next_id: Cell<u32>,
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
        self.cancelled.load(Ordering::Relaxed) || self.expired.load(Ordering::Relaxed)
    }

    /// The error for a stopped script. Cancelling wins when both apply.
    fn stopped(&self) -> Option<ScriptError> {
        if self.cancelled.load(Ordering::Relaxed) {
            Some(cancelled())
        } else if self.expired.load(Ordering::Relaxed) {
            Some(self.timeout())
        } else {
            None
        }
    }

    fn stop_message(&self) -> &'static str {
        if self.cancelled.load(Ordering::Relaxed) {
            "the task was cancelled"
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
        sink: RefCell::new(Sink::new(job.output_cap, job.spill_dir.clone(), job.spill_bytes)),
        store: RefCell::new(job.store.clone()),
        store_bytes: Cell::new(store_bytes),
        expired: Arc::new(AtomicBool::new(false)),
        cancelled,
        deadline: job.deadline,
        time: job.time,
        results,
        outstanding: job.outstanding.clone(),
        pending: RefCell::new(HashMap::new()),
        pending_bytes: Cell::new(0),
        next_id: Cell::new(0),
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
    let denied = NoModules {
        message: format!("`import` is not available: this script is not Node. {hint}"),
        asked: Arc::default(),
        loads: Arc::default(),
    };
    runtime.set_loader(denied.clone(), denied.clone());
    let context = Context::full(&runtime).map_err(|e| from_js_error(None, &e, shared))?;
    context.with(|ctx| {
        let hooks = install(&ctx, &job.calls, shared, &functions, &hint)
            .map_err(|e| from_js_error(Some(&ctx), &e, shared))?;
        let main = compile(&ctx, &job.code, &hint, &denied, shared)?;
        drive(&ctx, &hooks, main, shared)
    })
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
    native.set(
        "call",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, name: String, args: String| -> rquickjs::Result<u32> {
                if state.check_stop() {
                    return Err(Exception::throw_message(&ctx, state.stop_message()));
                }
                let bytes = args.len();
                let id =
                    state.start_call(bytes).map_err(|message| Exception::throw_message(&ctx, &message))?;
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
    modules: &NoModules,
    shared: &Shared,
) -> Result<Function<'js>, ScriptError> {
    let options = eval_options(SCRIPT_FILE);
    let wrapped = format!("(async () => {{{code}\n}})");
    ctx.eval_with_options(wrapped, options).map_err(|e| {
        let caught = matches!(e, JsError::Exception).then(|| ctx.catch());
        let stack = caught
            .as_ref()
            .and_then(JsValue::as_object)
            .and_then(|o| o.get::<_, Option<String>>("stack").ok().flatten())
            .unwrap_or_default();
        let mut error = match (shared.stopped(), &caught) {
            (Some(stopped), _) => stopped,
            (None, Some(value)) => describe_value(value),
            (None, None) => from_js_error(Some(ctx), &e, shared),
        };
        if error.kind == ErrorKind::Thrown {
            error.kind = ErrorKind::Syntax;
            if probe_affordable(code.len(), shared.deadline.saturating_duration_since(Instant::now()))
                && names_an_import(ctx, code, &stack, modules)
            {
                error.message = format!("`import` is not available: this script is not Node. {hint}");
            }
        }
        error
    })
}

/// Sources above this size are not probed: parsing them a second time costs time the script's
/// deadline may not have.
const PROBE_MAX_SOURCE_BYTES: usize = 256 * 1024;
/// The probe is skipped when less than this is left of the deadline.
const PROBE_MIN_TIME_LEFT: Duration = Duration::from_millis(100);

fn probe_affordable(source_bytes: usize, time_left: Duration) -> bool {
    source_bytes <= PROBE_MAX_SOURCE_BYTES && time_left >= PROBE_MIN_TIME_LEFT
}

/// Whether the script that failed to compile (with `stack` as the error's trace) contains an
/// `import`. Either the source is a module that imports something, which the real parser shows
/// by asking the resolver, or it is not valid as a module for another reason (a top-level
/// `return`, sloppy-mode syntax), the script-mode error sits right after an `import` word, and
/// that statement on its own is a real import declaration.
/// `export` alone or a hashbang line is not an import.
///
/// Modules are only declared: compiled, never evaluated, so no code runs and nothing is loaded.
fn names_an_import(ctx: &Ctx<'_>, code: &str, stack: &str, modules: &NoModules) -> bool {
    let (asked, declared) = declares_import(ctx, code, modules);
    if asked {
        return true;
    }
    if declared {
        return false;
    }
    let Some(start) = import_before_error(code, stack) else { return false };
    // A word in a comment or string is not an import: the statement alone has to be one.
    let rest = &code[start..];
    let line_end = rest.find(['\n', '\r', '\u{2028}', '\u{2029}']).unwrap_or(rest.len());
    let semicolon = rest.find(';').map_or(rest.len(), |at| at + 1);
    [line_end, semicolon].into_iter().any(|end| {
        let mut end = end.min(PROBE_MAX_STATEMENT_BYTES.min(rest.len()));
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        declares_import(ctx, &rest[..end], modules).0
    })
}

/// The longest statement tried as an import declaration.
const PROBE_MAX_STATEMENT_BYTES: usize = 4096;

/// Declares `code` as a module. Returns whether the resolver was asked (it holds an import) and
/// whether the module parsed at all.
fn declares_import(ctx: &Ctx<'_>, code: &str, modules: &NoModules) -> (bool, bool) {
    modules.asked.store(false, Ordering::SeqCst);
    let declared = Module::declare(ctx.clone(), "import-probe", code).is_ok();
    // A failed compile leaves its exception pending.
    drop(ctx.catch());
    // Declaring resolves the module's imports after parsing it, and the resolver refuses.
    (modules.asked.load(Ordering::SeqCst), declared)
}

/// Byte offset of the standalone `import` word that the error at the position in `stack` follows
/// directly: the error is on an identifier, `{`, `*` or a string. QuickJS counts columns in bytes.
fn import_before_error(code: &str, stack: &str) -> Option<usize> {
    let (line, column) = position_from_stack(stack)?;
    // The script sits behind `(async () => {` on its first line.
    let column = if line == 1 { column.checked_sub(WRAPPER_PREFIX_BYTES)? } else { column };
    let column = usize::try_from(column.checked_sub(1)?).ok()?;
    let bytes = code.as_bytes();
    let mut line_start = 0;
    let mut current = 1;
    let mut at = 0;
    while current < line {
        match bytes.get(at)? {
            b'\r' if bytes.get(at + 1) == Some(&b'\n') => {
                at += 2;
                current += 1;
            }
            b'\n' | b'\r' => {
                at += 1;
                current += 1;
            }
            // U+2028 and U+2029 are `E2 80 A8` and `E2 80 A9`.
            0xe2 if bytes.get(at + 1) == Some(&0x80) && matches!(bytes.get(at + 2), Some(0xa8 | 0xa9)) => {
                at += 3;
                current += 1;
            }
            _ => at += 1,
        }
        line_start = at;
    }
    let at = line_start.checked_add(column)?;
    let token = code.get(at..)?.chars().next()?;
    if !(token.is_alphabetic() || matches!(token, '_' | '$' | '{' | '*' | '"' | '\'')) {
        return None;
    }
    let before = code[..at].trim_end();
    let head = before.strip_suffix("import")?;
    let standalone =
        !head.chars().next_back().is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '.'));
    standalone.then_some(head.len())
}

/// `(async () => {`, which the script is wrapped in.
const WRAPPER_PREFIX_BYTES: u32 = 14;

/// Line and column (both 1-based) of the first script frame in a QuickJS stack.
fn position_from_stack(stack: &str) -> Option<(u32, u32)> {
    let marker = format!("{SCRIPT_FILE}:");
    stack.lines().find_map(|frame| {
        let after = &frame[frame.find(&marker)? + marker.len()..];
        let (line, column) = after.split_once(':')?;
        let column: String = column.chars().take_while(char::is_ascii_digit).collect();
        Some((line.parse().ok()?, column.parse().ok()?))
    })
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
                Ok(value) => describe_value(&value),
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
            let error = describe_thrown(hooks, &thrown);
            Err(shared.stopped().unwrap_or(error))
        }
        None => Err(ScriptError::new(
            ErrorKind::Thrown,
            "Error",
            "the script never finished: its promise is still pending and nothing is left to run",
        )),
    }
}

/// Describes what the script threw through the prelude, falling back to reading the value
/// directly when the prelude's answer is unusable.
fn describe_thrown<'js>(hooks: &Hooks<'js>, thrown: &JsValue<'js>) -> ScriptError {
    let described = hooks
        .describe
        .call::<_, String>((thrown.clone(),))
        .ok()
        .and_then(|json| serde_json::from_str::<Value>(&json).ok())
        .filter(|error| error.get("name").is_some_and(Value::is_string) && error.get("message").is_some());
    match described {
        Some(error) => script_error(&error),
        None => describe_value(thrown),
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
        return ScriptError::new(ErrorKind::Thrown, "Error", "threw a non-Error value");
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
            Some(ctx) => describe_value(&ctx.catch()),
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
    /// Set when the resolver was asked for a module.
    asked: Arc<AtomicBool>,
    /// Modules the loader was asked to load.
    loads: Arc<AtomicUsize>,
}

impl rquickjs::loader::Resolver for NoModules {
    fn resolve<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        _base: &str,
        _name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        self.asked.store(true, Ordering::SeqCst);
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
        self.loads.fetch_add(1, Ordering::SeqCst);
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
    use super::*;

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
            spill_bytes: 0,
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
            tasks.send(Task { id, name: "big".into(), args: HALTED_REPLY.into() }).unwrap();
        }
        let (answers, replies) = mpsc::channel::<Reply>();
        let (active, outstanding) = (AtomicUsize::new(CALLS as usize), AtomicUsize::new(0));
        let (cancel, stop) = (AtomicBool::new(false), AtomicBool::new(false));
        let one = serve(
            &host,
            "big",
            Value::Null,
            (Instant::now() + Duration::from_secs(60), &cancel, &stop),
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
            let deadline = Instant::now() + Duration::from_millis(20);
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
            let text = pool.dispatch_with("big", "{}", |_| {
                if deadline_passes {
                    while Instant::now() < deadline {
                        std::hint::spin_loop();
                    }
                } else {
                    cancel.store(true, Ordering::SeqCst);
                }
                Value::Null
            });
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
            let text = pool.dispatch("echo", "{}");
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
            pool.answer_without_worker(&answers, id, "cannot start a host call thread: x", || false);
        }
        let texts: Vec<String> = replies.try_iter().map(|r| r.text).collect();
        assert_eq!(texts, vec!["{}".to_owned(); 16]);
        assert_eq!(outstanding.load(Ordering::SeqCst), 1);
    }

    /// Declaring the module for the diagnostic runs none of its code and loads nothing: the
    /// resolver is asked once and refuses.
    #[test]
    fn the_module_probe_compiles_only() {
        let denied = NoModules { message: "no".into(), asked: Arc::default(), loads: Arc::default() };
        let runtime = Runtime::new().unwrap();
        runtime.set_loader(denied.clone(), denied.clone());
        let context = Context::full(&runtime).unwrap();
        context.with(|ctx| {
            ctx.globals().set("ran", false).unwrap();
            assert!(names_an_import(&ctx, "globalThis.ran = true; import fs from 'node:fs';", "", &denied));
            assert!(!ctx.globals().get::<_, bool>("ran").unwrap(), "module code ran");
            assert!(denied.asked.load(Ordering::SeqCst));
            assert_eq!(denied.loads.load(Ordering::SeqCst), 0);
            assert!(!names_an_import(&ctx, "let = ;", "", &denied));
            assert!(!names_an_import(&ctx, "import fs from 'x'; let = ;", "", &denied));
            assert!(!denied.asked.load(Ordering::SeqCst), "a module that does not parse is never resolved");
        });
    }
    #[test]
    fn the_probe_is_skipped_for_big_sources_and_short_deadlines() {
        let long = Duration::from_secs(10);
        assert!(probe_affordable(PROBE_MAX_SOURCE_BYTES, long));
        assert!(!probe_affordable(PROBE_MAX_SOURCE_BYTES + 1, long));
        assert!(!probe_affordable(10, PROBE_MIN_TIME_LEFT - Duration::from_millis(1)));
        assert!(probe_affordable(10, PROBE_MIN_TIME_LEFT));
    }

    #[test]
    fn the_error_position_rule_needs_a_standalone_import_before_the_token() {
        // Columns are bytes: `é` is two.
        let at = |line: u32, column: u32| format!("    at script:{line}:{column}\n");
        assert!(import_before_error("text('é'); import fs from 'a'; return 1", &at(1, 34)).is_some());
        assert!(import_before_error("text('é'); import fs from 'a'; return 1", &at(1, 33)).is_none());
        assert!(import_before_error("a\u{2028}text('😀');import fs from 'a'", &at(2, 21)).is_some());
        // Line 1 is shifted by the wrapper; later lines are not.
        assert!(import_before_error("import fs from 'a'; return 1", &at(1, 22)).is_some());
        assert!(import_before_error("x;\n  import {a} from 'a'", &at(2, 10)).is_some());
        assert!(import_before_error("x;\r\nimport 'a'", &at(2, 8)).is_some());
        assert!(import_before_error("x.import fs", &at(1, 22)).is_none());
        assert!(import_before_error("reimport fs", &at(1, 21)).is_none());
        assert!(import_before_error("import fs", "").is_none());
        assert!(import_before_error("let = ;", &at(1, 20)).is_none());
    }
}
