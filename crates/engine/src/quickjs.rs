//! QuickJS backend (via `rquickjs`).

use std::any::Any;
use std::cell::RefCell;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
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
        _cancel: &AtomicBool,
    ) -> Outcome {
        let start = Instant::now();
        let parsed = match source::parse(source) {
            Ok(parsed) => parsed,
            Err(message) => {
                let error = ScriptError::new(ErrorKind::Source, "SourceError", message);
                return outcome(start, Collected::empty(), Some(error));
            }
        };
        let time = parsed.timeout.map_or(limits.time, |t| t.min(limits.time));
        let output_cap = parsed.max_output_tokens.map_or(limits.output_bytes, |t| {
            limits.output_bytes.min(usize::try_from(t.saturating_mul(BYTES_PER_TOKEN)).unwrap_or(usize::MAX))
        });
        let job = Job {
            code: parsed.code,
            host,
            deadline: start + time,
            time,
            memory_bytes: limits.memory_bytes,
            output_cap,
            store: store.clone(),
        };
        let joined = thread::Builder::new()
            .name("ader-quickjs".into())
            .stack_size(THREAD_STACK_BYTES)
            .spawn(move || execute(job))
            .map_err(|e| format!("cannot start the script thread: {e}"))
            .and_then(|handle| {
                handle.join().map_err(|p| format!("the script thread died: {}", panic_text(&*p)))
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

fn outcome(start: Instant, output: Collected, error: Option<ScriptError>) -> Outcome {
    let truncated =
        output.full_output.map(|full_output| Truncation { omitted_bytes: output.omitted_bytes, full_output });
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
        Self { text: String::new(), omitted_bytes: 0, full_output: None }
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

/// Placeholder until the cancel flag is threaded to the script thread.
static NOT_CANCELLED: AtomicBool = AtomicBool::new(false);

struct Job {
    code: String,
    host: Arc<dyn Host>,
    deadline: Instant,
    time: Duration,
    memory_bytes: usize,
    output_cap: usize,
    store: Store,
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
    /// Set once the deadline passed. Sticky, so a script cannot recover by catching an error.
    expired: Arc<AtomicBool>,
    deadline: Instant,
    time: Duration,
}

impl Shared {
    fn timeout(&self) -> ScriptError {
        ScriptError::new(
            ErrorKind::Timeout,
            "Timeout",
            format!("the script exceeded the time limit of {}", format_duration(self.time)),
        )
    }

    fn check_deadline(&self) -> bool {
        if Instant::now() >= self.deadline {
            self.expired.store(true, Ordering::Relaxed);
        }
        self.expired.load(Ordering::Relaxed)
    }
}

fn execute(job: Job) -> Done {
    let shared = Rc::new(Shared {
        sink: RefCell::new(Sink::new(job.output_cap)),
        store: RefCell::new(job.store.clone()),
        expired: Arc::new(AtomicBool::new(false)),
        deadline: job.deadline,
        time: job.time,
    });
    let mut error = run_script(&job, &shared).err();
    let mut output = shared.sink.borrow_mut().finish().unwrap_or_else(|message| {
        error.get_or_insert_with(|| ScriptError::engine(message));
        Collected::empty()
    });
    if output.full_output.is_none() {
        output.omitted_bytes = 0;
    }
    let store = error.is_none().then(|| std::mem::take(&mut *shared.store.borrow_mut()));
    Done { output, error, store }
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
    runtime.set_interrupt_handler(Some(Box::new(move || flag.check_deadline())));
    let denied = NoModules { message: format!("`import` is not available: this script is not Node. {hint}") };
    runtime.set_loader(denied.clone(), denied);
    let context = Context::full(&runtime).map_err(|e| from_js_error(None, &e, shared))?;
    context.with(|ctx| {
        let run = install(&ctx, &job.host, shared, &functions, &hint)
            .map_err(|e| from_js_error(Some(&ctx), &e, shared))?;
        let main = compile(&ctx, &job.code, &hint, shared)?;
        drive(&ctx, &run, main, shared)
    })
}

/// Builds the host bridge and evaluates the prelude; returns the prelude's `run` function.
fn install<'js>(
    ctx: &Ctx<'js>,
    host: &Arc<dyn Host>,
    shared: &Rc<Shared>,
    functions: &[String],
    hint: &str,
) -> rquickjs::Result<Function<'js>> {
    let native = Object::new(ctx.clone())?;

    let host = host.clone();
    let state = shared.clone();
    native.set(
        "call",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, name: String, args: String| -> rquickjs::Result<String> {
                if state.check_deadline() {
                    return Err(Exception::throw_message(&ctx, "time limit exceeded"));
                }
                let args = serde_json::from_str(&args).unwrap_or(Value::Null);
                let result = catch_unwind(AssertUnwindSafe(|| {
                    let ctx = CallContext { deadline: state.deadline, cancel: &NOT_CANCELLED };
                    host.call(&name, args, &ctx)
                }));
                // The call may have used up the time; stop the script instead of letting it continue.
                if state.check_deadline() {
                    return Err(Exception::throw_message(&ctx, "time limit exceeded"));
                }
                let reply = match result {
                    Ok(Ok(value)) => json!({ "ok": true, "value": value }),
                    Ok(Err(e)) => {
                        json!({ "ok": false, "name": e.name, "message": e.message, "fields": e.fields })
                    }
                    Err(p) => json!({
                        "ok": false,
                        "name": "Error",
                        "message": format!("host function `{name}` panicked: {}", panic_text(&*p)),
                        "fields": {},
                    }),
                };
                Ok(reply.to_string())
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
        Function::new(ctx.clone(), move |key: String, json: Option<String>| {
            let mut store = state.store.borrow_mut();
            match json.and_then(|j| serde_json::from_str(&j).ok()) {
                Some(value) => store.insert(key, value),
                None => store.remove(&key),
            };
        })?,
    )?;

    let options = eval_options(PRELUDE_FILE);
    let factory: Function = ctx.eval_with_options(PRELUDE, options)?;
    factory.call((native, functions.to_vec(), hint))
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

/// Runs the job queue until the script's promise settles, the deadline passes, or nothing is left.
fn drive<'js>(
    ctx: &Ctx<'js>,
    run: &Function<'js>,
    main: Function<'js>,
    shared: &Shared,
) -> Result<(), ScriptError> {
    let promise: Promise = run.call((main,)).map_err(|e| from_js_error(Some(ctx), &e, shared))?;
    // The interrupt handler stops a job that runs too long, so draining cannot run past the deadline.
    let drained = ctx.drain_jobs();
    if shared.expired.load(Ordering::Relaxed) {
        return Err(shared.timeout());
    }
    if let Err(e) = drained {
        return Err(match e.into_value(ctx) {
            Ok(value) => describe_value(&value),
            Err(e) => from_js_error(Some(ctx), &e, shared),
        });
    }
    let Some(settled) = promise.result::<String>() else {
        return Err(ScriptError::new(
            ErrorKind::Thrown,
            "Error",
            "the script never finished: its promise is still pending and nothing is left to run",
        ));
    };
    let json = settled.map_err(|e| from_js_error(Some(ctx), &e, shared))?;
    let report: Value = serde_json::from_str(&json)
        .map_err(|e| ScriptError::engine(format!("unreadable script result: {e}")))?;
    match report.get("error") {
        None => Ok(()),
        Some(error) => Err(script_error(error)),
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
    if shared.expired.load(Ordering::Relaxed) {
        return shared.timeout();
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
