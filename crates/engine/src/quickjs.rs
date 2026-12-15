//! QuickJS backend (via `rquickjs`).

use std::cell::{Cell, RefCell};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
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
/// How often the caller thread looks at the cancel flag.
const CANCEL_POLL: Duration = Duration::from_millis(5);

/// Runs scripts as JavaScript in QuickJS, one fresh runtime on its own thread per run.
///
/// Host calls run synchronously at the moment the script invokes them, so calls under
/// `Promise.all` execute one after another, not concurrently. Their duration counts toward the
/// time limit, which is checked again after each call returns.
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
        let (calls, requests) = mpsc::channel::<Msg>();
        let job = Job {
            code: parsed.code,
            deadline,
            time,
            memory_bytes: limits.memory_bytes,
            output_cap,
            spill_dir: limits.spill_dir.clone(),
            spill_bytes: limits.spill_bytes,
            spill_mask: limits.spill_mask.clone(),
            store: store.clone(),
            host: host.clone(),
            calls: calls.clone(),
        };
        // Quickjs closures must be `'static`, so the worker cannot borrow `cancel`. Host calls
        // therefore run on this thread, which holds the real flag, and the worker sees the flag
        // through `relayed`, updated at least every `CANCEL_POLL` and around each host call.
        let relayed = Arc::new(AtomicBool::new(cancel.load(Ordering::SeqCst)));
        let joined = thread::scope(|scope| {
            let relay = relayed.clone();
            let spawned = thread::Builder::new()
                .name("ader-quickjs".into())
                .stack_size(THREAD_STACK_BYTES)
                .spawn_scoped(scope, move || {
                    // Tells the loop below that the worker ended, also when it panicked.
                    let _finished = Finished(calls);
                    execute(job, relay)
                })
                .map_err(|e| format!("cannot start the script thread: {e}"))?;
            loop {
                match requests.recv_timeout(CANCEL_POLL) {
                    Ok(Msg::Call { name, args, reply }) => {
                        let text = serve(&*host, &name, args, deadline, cancel, &relayed, output_cap);
                        // The worker is gone only if it died, which `join` reports.
                        let _ = reply.send(text);
                    }
                    Ok(Msg::Finished) | Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {
                        if cancel.load(Ordering::SeqCst) {
                            relayed.store(true, Ordering::SeqCst);
                        }
                    }
                }
            }
            spawned.join().map_err(|_| "the script thread died".to_owned())
        });
        match joined {
            Ok(done) => {
                if let (None, Some(new_store)) = (&done.error, done.store) {
                    *store = new_store;
                }
                outcome(start, done.output, done.error)
            }
            Err(message) => outcome(start, Collected::empty(), Some(ScriptError::engine(message))),
        }
    }
}

/// Worker-to-caller messages: host calls run on the caller's thread, which owns the cancel flag.
enum Msg {
    Call { name: String, args: Value, reply: mpsc::Sender<String> },
    Finished,
}

/// Sends [`Msg::Finished`] when dropped, so the caller notices the worker ending, even by a panic.
struct Finished(mpsc::Sender<Msg>);

impl Drop for Finished {
    fn drop(&mut self) {
        let _ = self.0.send(Msg::Finished);
    }
}

/// Runs one host call and returns the JSON reply for the prelude. A cancel seen before the call
/// skips it; the worker then stops the script as it does for a passed deadline.
fn serve(
    host: &dyn Host,
    name: &str,
    args: Value,
    deadline: Instant,
    cancel: &AtomicBool,
    relayed: &AtomicBool,
    error_cap: usize,
) -> String {
    if cancel.load(Ordering::SeqCst) {
        relayed.store(true, Ordering::SeqCst);
        return "{}".into();
    }
    let result = catch_unwind(AssertUnwindSafe(|| host.call(name, args, &CallContext { deadline, cancel })));
    if cancel.load(Ordering::SeqCst) {
        relayed.store(true, Ordering::SeqCst);
    }
    let reply = match result {
        Ok(Ok(value)) => json!({ "ok": true, "value": value }),
        Ok(Err(e)) => {
            let e = bound::bound(&e.name, &e.message, &e.fields, error_cap.max(ERROR_FLOOR));
            json!({ "ok": false, "name": e.name, "message": e.message, "fields": e.fields })
        }
        // The payload is not forwarded: it may hold anything the host function saw. (Rust's default
        // panic hook still prints it to stderr, the user's terminal.)
        Err(_) => json!({
            "ok": false,
            "name": "Error",
            "message": format!("host function `{name}` panicked"),
            "fields": {},
        }),
    };
    reply.to_string()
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
    spill_mask: Option<crate::SpillMaskFactory>,
    store: Store,
    calls: mpsc::Sender<Msg>,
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
}

fn entry_bytes(key: &str, value: &Value) -> usize {
    key.len() + value.to_string().len()
}

impl Shared {
    fn timeout(&self) -> ScriptError {
        ScriptError::new(
            ErrorKind::Timeout,
            "Timeout",
            format!("the script exceeded the time limit of {}", format_duration(self.time)),
        )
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
            Some(ScriptError::new(ErrorKind::Cancelled, "Cancelled", "the task was cancelled"))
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

fn execute(job: Job, cancelled: Arc<AtomicBool>) -> Done {
    let store_bytes = job.store.iter().map(|(key, value)| entry_bytes(key, value)).sum();
    let shared = Rc::new(Shared {
        sink: RefCell::new(Sink::new(
            job.output_cap,
            job.spill_dir.clone(),
            job.spill_bytes,
            job.spill_mask.clone(),
        )),
        store: RefCell::new(job.store.clone()),
        store_bytes: Cell::new(store_bytes),
        expired: Arc::new(AtomicBool::new(false)),
        cancelled,
        deadline: job.deadline,
        time: job.time,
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
    let denied = NoModules { message: format!("`import` is not available: this script is not Node. {hint}") };
    runtime.set_loader(denied.clone(), denied);
    let context = Context::full(&runtime).map_err(|e| from_js_error(None, &e, shared))?;
    context.with(|ctx| {
        let hooks = install(&ctx, &job.calls, shared, &functions, &hint)
            .map_err(|e| from_js_error(Some(&ctx), &e, shared))?;
        let main = compile(&ctx, &job.code, &hint, shared)?;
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
            move |ctx: Ctx<'js>, name: String, args: String| -> rquickjs::Result<String> {
                if state.check_stop() {
                    return Err(Exception::throw_message(&ctx, state.stop_message()));
                }
                let args = serde_json::from_str(&args).unwrap_or(Value::Null);
                let (reply, answer) = mpsc::channel();
                let sent = calls.send(Msg::Call { name, args, reply });
                let text = sent.ok().and_then(|()| answer.recv().ok());
                // The call may have used up the time or seen a cancel; stop the script instead
                // of letting it continue.
                if state.check_stop() {
                    return Err(Exception::throw_message(&ctx, state.stop_message()));
                }
                text.ok_or_else(|| Exception::throw_message(&ctx, "the host is not available"))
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
    Ok(Hooks { show: helpers.get("show")?, describe: helpers.get("describe")? })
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
        let mut error = from_js_error(Some(ctx), &e, shared);
        if error.kind == ErrorKind::Thrown {
            error.kind = ErrorKind::Syntax;
            if uses_static_import(code) {
                error.message = format!("`import` is not available: this script is not Node. {hint}");
            }
        }
        error
    })
}

fn uses_static_import(code: &str) -> bool {
    code.lines().any(|line| {
        line.trim_start().strip_prefix("import").is_some_and(|rest| {
            rest.chars().next().is_some_and(|c| !(c.is_alphanumeric() || matches!(c, '_' | '$' | '(' | '.')))
        })
    })
}

/// Runs the script and the job queue until its promise settles, the script is stopped, or
/// nothing is left to run.
///
/// The verdict is the promise's own state, read natively: nothing the script can replace
/// (`Promise.prototype.then`, `JSON`, `Function.prototype.call`, ...) takes part in it. The
/// prelude's helpers only supply the description of a failure or the text of the return
/// value, and when they misbehave the outcome stays a failure.
fn drive<'js>(
    ctx: &Ctx<'js>,
    hooks: &Hooks<'js>,
    main: Function<'js>,
    shared: &Shared,
) -> Result<(), ScriptError> {
    let promise: Promise = main.call(()).map_err(|e| from_js_error(Some(ctx), &e, shared))?;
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
    let settled = promise.result::<JsValue>();
    match settled {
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
