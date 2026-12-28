use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use ader_engine::{render, CallContext, Engine, ErrorKind, Host, HostError, Limits, Outcome, QuickJs, Store};
use serde_json::{json, Map, Value};
use tempfile::TempDir;

/// Host fake that records every call.
#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<(String, Value)>>,
    saw_cancel: AtomicBool,
}

impl Fake {
    fn calls(&self) -> Vec<(String, Value)> {
        self.calls.lock().unwrap().clone()
    }
}

impl Host for Fake {
    fn functions(&self) -> Vec<String> {
        ["fs.read", "fs.write", "exec", "fail", "sleep", "boom", "waitcancel", "past_deadline"]
            .map(String::from)
            .to_vec()
    }

    fn call(&self, function: &str, args: Value, ctx: &CallContext<'_>) -> Result<Value, HostError> {
        self.calls.lock().unwrap().push((function.into(), args.clone()));
        match function {
            "waitcancel" => {
                while Instant::now() < ctx.deadline {
                    if ctx.is_cancelled() {
                        self.saw_cancel.store(true, Ordering::SeqCst);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(Value::Null)
            }
            // Returns once the deadline has passed, whatever time the setup took.
            "past_deadline" => {
                while Instant::now() < ctx.deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(Value::Null)
            }
            "fs.read" => {
                Ok(json!({ "text": format!("contents of {}", args["path"].as_str().unwrap_or("?")) }))
            }
            "fs.write" | "exec" => Ok(Value::Null),
            "sleep" => {
                std::thread::sleep(Duration::from_millis(args["ms"].as_u64().unwrap_or(0)));
                Ok(Value::Null)
            }
            "fail" => {
                let mut fields = Map::new();
                fields.insert("rule".into(), json!("no-secrets"));
                fields.insert("path".into(), args["path"].clone());
                Err(HostError { name: "Violation".into(), message: "blocked by policy".into(), fields })
            }
            "boom" => panic!("host exploded"),
            other => Err(HostError::new(format!("unknown function {other}"))),
        }
    }
}

thread_local! {
    /// Each test has a thread of its own, so this goes with the test. Some leave 20 MB in it.
    static SPILL: TempDir = tempfile::tempdir().expect("temp dir");
}

fn spill_dir() -> PathBuf {
    SPILL.with(|dir| dir.path().to_path_buf())
}

fn limits() -> Limits {
    Limits {
        memory_bytes: 64 << 20,
        time: Duration::from_secs(10),
        output_bytes: 64 << 10,
        spill_dir: spill_dir(),
        spill_dir_fd: None,
        spill_bytes: u64::MAX,
        spill_mask: None,
        concurrent_calls: 4,
        max_reply_bytes: 32 << 20,
        max_pending_reply_bytes: 64 << 20,
    }
}

fn run_with(source: &str, limits: &Limits, store: &mut Store) -> (Outcome, Arc<Fake>) {
    run_cancellable(source, limits, store, &AtomicBool::new(false))
}

fn run_cancellable(
    source: &str,
    limits: &Limits,
    store: &mut Store,
    cancel: &AtomicBool,
) -> (Outcome, Arc<Fake>) {
    let host = Arc::new(Fake::default());
    (QuickJs.run(source, host.clone(), limits, store, cancel), host)
}

/// Blocks until the fake host has been entered `count` times. The watchdog only ends a hang.
fn wait_for_calls(host: &Fake, count: usize) {
    let watchdog = Instant::now() + Duration::from_secs(30);
    while host.calls().len() < count {
        assert!(Instant::now() < watchdog, "the script never reached the host");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn run(source: &str) -> Outcome {
    run_with(source, &limits(), &mut Store::new()).0
}

fn failure(source: &str) -> ader_engine::ScriptError {
    let outcome = run(source);
    assert!(!outcome.ok, "expected failure: {outcome:?}");
    outcome.error.expect("failed outcome carries an error")
}

#[test]
fn engine_is_named_quickjs() {
    assert_eq!(QuickJs.name(), "quickjs");
}

#[test]
fn output_return_value_and_console() {
    let outcome = run("text('a'); text({ b: 1 }); console.log('x', 2, 'y'); console.error('e'); return [1];");
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(outcome.output, "a\n{\n  \"b\": 1\n}\nx 2 y\ne\n[\n  1\n]");
    assert!(outcome.truncated.is_none());
    assert_eq!(run("return undefined").output, "");
    assert_eq!(run("text(undefined); text(null)").output, "undefined\nnull");
}

#[test]
fn render_completed_and_failed() {
    let ok = render(&run("text('hi')"));
    assert!(ok.starts_with("Script completed in "), "{ok}");
    assert!(ok.ends_with("s\nhi"), "{ok}");
    let failed = render(&run("text('before');\nthrow new TypeError('bad');"));
    let lines: Vec<&str> = failed.lines().collect();
    assert!(lines[0].starts_with("Script failed in "), "{failed}");
    assert_eq!(&lines[1..], ["before", "TypeError: bad (line 2)"]);
}

#[test]
fn tools_are_nested_and_return_promises() {
    let (outcome, host) = run_with(
        "const r = await tools.fs.read({ path: 'a.txt' });
         await tools.exec({ cmd: 'ls' });
         const p = tools.fs.write({ path: 'b', content: 'x' });
         text([typeof p.then, typeof tools.fs.read, typeof tools.exec].join(' '));
         await p;
         return r.text;",
        &limits(),
        &mut Store::new(),
    );
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(outcome.output, "function function function\ncontents of a.txt");
    assert_eq!(
        host.calls(),
        vec![
            ("fs.read".to_string(), json!({ "path": "a.txt" })),
            ("exec".to_string(), json!({ "cmd": "ls" })),
            ("fs.write".to_string(), json!({ "path": "b", "content": "x" })),
        ]
    );
}

#[test]
fn api_lists_function_names() {
    let outcome = run("return api()");
    assert!(outcome.output.contains("\"fs.read\"") && outcome.output.contains("\"exec\""), "{outcome:?}");
}

#[test]
fn host_error_fields_are_visible_in_catch() {
    let outcome = run("try { await tools.fail({ path: '.env' }); } catch (e) {
           text([e.name, e.message, e.rule, e.path, e instanceof Error].join(' '));
         }");
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(outcome.output, "Violation blocked by policy no-secrets .env true");
}

#[test]
fn uncaught_host_error_reports_name_message_fields_and_call_line() {
    let outcome = run("text('start');\nawait tools.fail({ path: 'k' });");
    let error = outcome.error.as_ref().unwrap();
    assert_eq!((error.kind, error.name.as_str(), error.line), (ErrorKind::Thrown, "Violation", Some(2)));
    assert_eq!(error.fields["rule"], json!("no-secrets"));
    let text = render(&outcome);
    assert!(
        text.ends_with(
            "start\nViolation: blocked by policy (line 2)\n{\"path\":\"k\",\"rule\":\"no-secrets\"}"
        ),
        "{text}"
    );
}

#[test]
fn host_panic_becomes_a_script_error() {
    let outcome = run("try { await tools.boom({}); } catch (e) { text(e.message); }");
    assert!(outcome.ok, "{outcome:?}");
    assert!(outcome.output.contains("host function `boom` panicked"), "{}", outcome.output);
    // The payload is not forwarded to the script.
    assert!(!outcome.output.contains("host exploded"), "{}", outcome.output);
}

#[test]
fn store_persists_only_on_success() {
    let mut store = Store::new();
    let (first, _) = run_with(
        "store('n', { a: [1, 2] }); store('gone', 1); text(load('n').a.length);",
        &limits(),
        &mut store,
    );
    assert!(first.ok, "{first:?}");
    assert_eq!(first.output, "2");
    assert_eq!(store["n"], json!({ "a": [1, 2] }));

    let (second, _) = run_with(
        "store('n', 'changed'); store('gone', undefined); store('new', 1); throw new Error('x');",
        &limits(),
        &mut store,
    );
    assert!(!second.ok);
    assert_eq!(store["n"], json!({ "a": [1, 2] }));
    assert!(store.contains_key("gone") && !store.contains_key("new"));

    let (third, _) = run_with(
        "text([load('n').a[1], load('missing')].join(' ')); store('gone', undefined);",
        &limits(),
        &mut store,
    );
    assert_eq!(third.output, "2 ");
    assert!(!store.contains_key("gone"));
}

#[test]
fn runs_do_not_share_globals() {
    let first = run("globalThis.leak = 1; Array.prototype.mine = 2; text('set');");
    assert!(first.ok);
    assert_eq!(run("text([typeof leak, typeof [].mine].join(' '))").output, "undefined undefined");
}

#[test]
fn node_habits_fail_with_a_helpful_message() {
    let hint = "this script is not Node. Use the host functions: tools.fs.read, tools.fs.write, tools.exec, tools.fail, tools.sleep, tools.boom, tools.waitcancel, tools.past_deadline";
    let cases = [
        ("require", "const fs = require('fs');"),
        ("process", "text(process.env.HOME);"),
        ("fs", "text(fs.readFileSync('a'));"),
        ("Buffer", "text(Buffer.from('a'));"),
        ("fetch", "await fetch('http://example.com');"),
        ("setTimeout", "await new Promise(r => setTimeout(r, 10));"),
        ("setInterval", "setInterval(() => {}, 10);"),
    ];
    for (name, source) in cases {
        let error = failure(source);
        assert_eq!(error.message, format!("`{name}` is not available: {hint}"), "{source}");
        assert_eq!(error.line, Some(1), "{source}");
    }
}

/// The name is looked for on the line that failed. Nothing about the functions themselves changes.
#[test]
fn a_call_of_a_function_that_does_not_exist_names_the_ones_there_are() {
    for (source, name) in [
        ("text(1);\nconst t = await tools.fs.readFile({ path: 'a' });", "tools.fs.readFile"),
        ("const f = 'a';\nif (!tools.fs.exists (f)) text(1)", "tools.fs.exists"),
        ("await tools.fail({ path: 'a' }).catch(() => 1);\nawait tools.fs.glob('*'); await tools.fs.read({ path: 'a' })", "tools.fs.glob"),
    ] {
        let error = failure(source);
        assert_eq!((error.name.as_str(), error.line), ("TypeError", Some(2)), "{error:?}");
        let expected = format!("not a function: `{name}` does not exist; there are tools.fs.read, tools.fs.write");
        assert_eq!(error.message, expected);
    }
    // Which of two it was is not known. Both are named, also one that is only part of a text.
    let error = failure("const s = 'tools.fs.stat()'; await tools.fs.glob('*'); await tools.fs.glob(s)");
    let expected = "not a function: `tools.fs.glob`, `tools.fs.stat` do not exist; there are tools.fs.read, tools.fs.write";
    assert_eq!(error.message, expected);
    // Something else on that line is no function, or it is not clear what.
    for source in [
        "await tools.fs.read({ path: 'a' }); const x = 1; x()",
        "const t = (await tools.fs.read({ path: 'a' })).text.lines()",
        "const s = 'tools.fs.glob'; s()",
    ] {
        assert_eq!(failure(source).message, "not a function", "{source}");
    }
    let shown = run("text([typeof tools.fs.glob, Boolean(tools.net), 'glob' in tools.fs].join(' '))");
    assert_eq!(shown.output, "undefined false false");
}

#[test]
fn import_fails_with_a_helpful_message() {
    let hint = "`import` is not available: this script is not Node. Use the host functions: tools.fs.read";
    let dynamic = failure("const m = await import('fs');");
    assert!(dynamic.message.contains(hint), "{dynamic:?}");
    let caught = run("try { await import('x'); } catch (e) { text(e.message.slice(0, 20)); }");
    assert_eq!(caught.output, "`import` is not avai");

    for source in
        ["import fs from 'fs';\ntext(1)", "text(0);\nimport { a } from \"b\";", "import 'side-effect';"]
    {
        let error = failure(source);
        assert_eq!(error.kind, ErrorKind::Syntax, "{source}");
        assert!(error.message.contains(hint), "{source}: {error:?}");
    }
}

#[test]
fn no_host_globals_leak() {
    let outcome = run(
        "text(['std', 'os', 'print', 'scriptArgs', 'loadScript', '__call', 'native', 'call', 'out'].filter(n => n in globalThis).join(','));
         text([typeof JSON, typeof Math, typeof Date, typeof RegExp, typeof Promise, typeof Map, typeof Set, typeof Symbol].join(' '));",
    );
    assert_eq!(outcome.output, "\nobject object function function function function function function");
}

#[test]
fn syntax_errors_carry_the_line() {
    let error = failure("text(1);\nlet = = 2;");
    assert_eq!(error.kind, ErrorKind::Syntax);
    assert_eq!(error.name, "SyntaxError");
    assert_eq!(error.line, Some(2), "{error:?}");
}

#[test]
fn line_numbers_are_the_models_own() {
    let plain = failure("text(1);\n\nthrow new Error('three');");
    assert_eq!((plain.name.as_str(), plain.line), ("Error", Some(3)));
    let with_options = failure("// @options: {\"timeout_ms\": 5000}\ntext(1);\n\nthrow new Error('four');");
    assert_eq!(with_options.line, Some(4));
    let first_line = failure("throw new Error('one')");
    assert_eq!(first_line.line, Some(1));
    let inside_function = failure("function f() {\n  null.x;\n}\nf();");
    assert_eq!(inside_function.line, Some(2));
}

#[test]
fn source_errors_are_reported_before_running() {
    for (source, message) in [
        (
            "// @options: {\"yield\": 1}\ntext(1)",
            "@options only supports `max_output_tokens` and `timeout_ms`; got `yield`",
        ),
        (
            "text(1)\n// @options: {}",
            "The // @options: line must be the first line of the input; found one on line 2",
        ),
        (
            "// @options: {\"timeout_ms\": 0}\ntext(1)",
            "@options field `timeout_ms` must be a positive integer up to 2147483647",
        ),
        ("  ", "Expected JavaScript source text (non-empty)."),
    ] {
        let (outcome, host) = run_with(source, &limits(), &mut Store::new());
        let error = outcome.error.expect(source);
        assert_eq!(error.kind, ErrorKind::Source, "{source}");
        assert!(error.message.starts_with(message), "{source}: {}", error.message);
        assert!(host.calls().is_empty());
    }
}

#[test]
fn non_error_throws_and_rejections_are_reported() {
    let thrown = failure("throw 'boom';");
    assert_eq!(
        (thrown.kind, thrown.message.as_str()),
        (ErrorKind::Thrown, "threw non-Error value: \"boom\"")
    );
    assert_eq!(failure("throw { code: 7 };").message, "threw non-Error value: {\"code\":7}");
    assert_eq!(failure("await Promise.reject(new RangeError('r'));").name, "RangeError");
    assert_eq!(failure("await Promise.reject(3);").message, "threw non-Error value: 3");
    let with_fields = failure("const e = new Error('m'); e.code = 'E1'; throw e;");
    assert_eq!(with_fields.fields["code"], json!("E1"));
}

/// A promise chain that returns each promise it creates runs the runtime out of memory inside a
/// promise job: QuickJS throws `null` out of the job and the main promise stays pending. That is a
/// memory failure, not a script that is waiting, at every size of the limit. The run is given a
/// minute, far more than it needs, so a loaded machine cannot fail it on time; the large limits
/// run in release builds only, where filling a gigabyte takes seconds, not minutes.
fn memory_chain_is_a_memory_error(mb: usize) {
    let limits = Limits { memory_bytes: mb << 20, time: Duration::from_secs(60), ..limits() };
    let source = "const f = () => Promise.resolve().then(f); f(); await new Promise(() => {});";
    let (outcome, _) = run_with(source, &limits, &mut Store::new());
    assert_eq!(outcome.error.as_ref().map(|e| e.kind), Some(ErrorKind::Memory), "{mb} MiB: {outcome:?}");
}

#[test]
fn memory_exhausted_inside_a_promise_job_is_a_memory_error_at_small_limits() {
    memory_chain_is_a_memory_error(8);
    memory_chain_is_a_memory_error(64);
}

#[test]
#[cfg_attr(debug_assertions, ignore = "filling this much memory takes minutes unoptimized")]
fn memory_exhausted_inside_a_promise_job_is_a_memory_error_at_large_limits() {
    memory_chain_is_a_memory_error(256);
    memory_chain_is_a_memory_error(1024);
}

/// The async forms: a loop in the main function that holds on to what it allocates, and one in a
/// function it starts; the first one ends through the prelude's description of a thrown value.
#[test]
fn memory_exhausted_in_async_loops_is_a_memory_error() {
    let limits = Limits { memory_bytes: 8 << 20, ..limits() };
    for source in [
        "const keep = []; while (true) { keep.push(new Array(64).fill(1)); await null; }",
        "const keep = [];
         (async () => { while (true) { keep.push(new Array(64).fill(1)); await null; } })();
         await new Promise(() => {});",
    ] {
        let (outcome, _) = run_with(source, &limits, &mut Store::new());
        assert_eq!(outcome.error.as_ref().map(|e| e.kind), Some(ErrorKind::Memory), "{source}: {outcome:?}");
    }
}

/// The probe must not run script code: replacing or deleting the global it might have used
/// changes nothing.
#[test]
fn the_memory_probe_does_not_use_the_script_visible_array_buffer() {
    let (outcome, _) = run_with(
        "let calls = 0;
         globalThis.ArrayBuffer = function () { calls++; text('probe ran script code'); };
         Promise.reject(null);
         await Promise.resolve(); await Promise.resolve();
         text('done');",
        &limits(),
        &mut Store::new(),
    );
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(outcome.output, "done");
    for source in [
        "delete globalThis.ArrayBuffer; Promise.reject(null); await new Promise(() => {});",
        "globalThis.ArrayBuffer = undefined; Promise.reject(null); await new Promise(() => {});",
    ] {
        let (outcome, _) = run_with(source, &limits(), &mut Store::new());
        let error = outcome.error.expect(source);
        assert_eq!(error.kind, ErrorKind::Thrown, "{source}: {error:?}");
        assert!(error.message.contains("never finished"), "{source}: {error:?}");
    }
}

/// Rejecting with `null` is checked once per rejection, so the check must be cheap: 10,000 of them
/// take milliseconds (a probe that copied megabytes each time took seconds and passed the deadline).
#[test]
fn many_reasonless_rejections_are_cheap() {
    let (outcome, _) = run_with(
        "for (let i = 0; i < 10000; i++) Promise.reject(null); text('done');",
        &limits(),
        &mut Store::new(),
    );
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(outcome.output, "done");
    assert!(outcome.duration < Duration::from_secs(2), "{:?}", outcome.duration);
}

/// A rejection with no reason is not a memory failure when the allocator has room.
#[test]
fn an_idle_script_is_not_a_memory_error_even_after_a_reasonless_rejection() {
    for source in [
        "await new Promise(() => {});",
        "Promise.reject(null); await new Promise(() => {});",
        "Promise.resolve().then(() => { throw null; }); await new Promise(() => {});",
        "Promise.reject(undefined); await new Promise(() => {});",
    ] {
        let (outcome, _) = run_with(source, &limits(), &mut Store::new());
        let error = outcome.error.expect(source);
        assert_eq!(error.kind, ErrorKind::Thrown, "{source}: {error:?}");
        assert!(error.message.contains("never finished"), "{source}: {error:?}");
    }
}

#[test]
fn a_script_that_never_settles_fails_instead_of_hanging() {
    let started = Instant::now();
    let error = failure("await new Promise(() => {});");
    assert!(error.message.contains("never finished"), "{error:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn endless_loop_hits_the_time_limit() {
    let limits = Limits { time: Duration::from_millis(200), ..limits() };
    let started = Instant::now();
    let (outcome, _) = run_with("text('begin'); while (true) {}", &limits, &mut Store::new());
    assert_eq!(outcome.error.as_ref().map(|e| e.kind), Some(ErrorKind::Timeout), "{outcome:?}");
    // A slow setup can use up the limit before the script starts, so only a prefix is certain.
    assert!(["", "begin"].contains(&outcome.output.as_str()), "{outcome:?}");
    assert!(started.elapsed() < Duration::from_secs(30));
    assert!(render(&outcome).contains("Timeout: the script exceeded the time limit of 200ms"));
}

#[test]
fn endless_async_loops_hit_the_time_limit() {
    let limits = Limits { time: Duration::from_millis(200), ..limits() };
    for source in [
        "while (true) { await null; }",
        // Constant space: returning the chained promise would build a chain that runs out of memory.
        "const f = () => { Promise.resolve().then(f); }; f(); await new Promise(() => {});",
        "while (true) { await tools.exec({}); }",
    ] {
        let started = Instant::now();
        let (outcome, _) = run_with(source, &limits, &mut Store::new());
        assert_eq!(outcome.error.as_ref().map(|e| e.kind), Some(ErrorKind::Timeout), "{source}: {outcome:?}");
        assert!(started.elapsed() < Duration::from_secs(3), "{source}");
    }
}

#[test]
fn a_loop_cannot_catch_its_way_out_of_the_timeout() {
    let limits = Limits { time: Duration::from_millis(200), ..limits() };
    let (outcome, _) =
        run_with("while (true) { try { while (true) {} } catch (e) {} }", &limits, &mut Store::new());
    assert_eq!(outcome.error.map(|e| e.kind), Some(ErrorKind::Timeout));
}

#[test]
fn time_in_host_calls_counts_and_is_checked_after_each_call() {
    let limits = Limits { time: Duration::from_secs(1), ..limits() };
    // The call returns only once the deadline has passed, so the check after it must fire.
    let (outcome, host) = run_with(
        "await tools.past_deadline({}); text('after'); await tools.exec({ n: 2 });",
        &limits,
        &mut Store::new(),
    );
    assert_eq!(outcome.error.as_ref().map(|e| e.kind), Some(ErrorKind::Timeout), "{outcome:?}");
    assert_eq!(outcome.output, "");
    assert_eq!(host.calls().len(), 1);
}

#[test]
fn options_can_only_lower_the_time_limit() {
    let lowered = Limits { time: Duration::from_secs(30), ..limits() };
    let (outcome, _) =
        run_with("// @options: {\"timeout_ms\": 150}\nwhile (true) {}", &lowered, &mut Store::new());
    assert_eq!(outcome.error.as_ref().map(|e| e.kind), Some(ErrorKind::Timeout));
    assert!(outcome.duration < Duration::from_secs(5));

    let raised = Limits { time: Duration::from_millis(150), ..limits() };
    let (outcome, _) =
        run_with("// @options: {\"timeout_ms\": 60000}\nwhile (true) {}", &raised, &mut Store::new());
    assert_eq!(outcome.error.as_ref().map(|e| e.kind), Some(ErrorKind::Timeout));
    assert!(outcome.duration < Duration::from_secs(5));
}

#[test]
fn memory_limit_gives_a_memory_error() {
    let limits = Limits { memory_bytes: 8 << 20, ..limits() };
    for source in [
        "const keep = []; while (true) keep.push(new Array(100000).fill(1));",
        "const keep = []; try { while (true) keep.push(new Array(100000).fill(1)); } catch (e) { text('caught'); }",
    ] {
        let (outcome, _) = run_with(source, &limits, &mut Store::new());
        let error = outcome.error.as_ref().unwrap_or_else(|| panic!("{source}: {outcome:?}"));
        assert_eq!(error.kind, ErrorKind::Memory, "{source}: {error:?}");
    }
    // The process is still fine and a later run works.
    assert!(run("text(1)").ok);
}

#[test]
fn deep_recursion_is_a_normal_error() {
    let error = failure("function f(n) { return f(n + 1) + 1; } f(0);");
    assert_eq!(error.kind, ErrorKind::Thrown);
    assert!(error.message.contains("stack"), "{error:?}");
    assert_eq!(failure("const f = async () => { await f(); }; await f();").kind, ErrorKind::Thrown);
}

#[test]
fn long_output_is_cut_and_the_full_text_is_kept() {
    let limits = Limits { output_bytes: 100, ..limits() };
    let (outcome, _) = run_with(
        "for (let i = 0; i < 50; i++) text('line ' + i + ' é'); return 'done';",
        &limits,
        &mut Store::new(),
    );
    assert!(outcome.ok, "{outcome:?}");
    assert!(outcome.output.len() <= 100);
    assert!(outcome.output.starts_with("line 0 é\nline 1 é\n"));
    let cut = outcome.truncated.as_ref().expect("truncated");
    let full = std::fs::read_to_string(cut.full_output.as_ref().unwrap()).unwrap();
    assert!(full.starts_with(&outcome.output) && full.ends_with("line 49 é\ndone"), "{full}");
    assert_eq!(cut.omitted_bytes as usize, full.len() - outcome.output.len());
    let text = render(&outcome);
    assert!(
        text.ends_with(&format!(
            "Output truncated: {} bytes omitted. Full output: {}",
            cut.omitted_bytes,
            cut.full_output.as_ref().unwrap().display()
        )),
        "{text}"
    );
    std::fs::remove_file(cut.full_output.as_ref().unwrap()).unwrap();
}

#[test]
fn cut_never_splits_a_multibyte_character() {
    for cap in 0..12 {
        let limits = Limits { output_bytes: cap, ..limits() };
        let (outcome, _) = run_with("text('€€€€')", &limits, &mut Store::new());
        assert!(outcome.ok);
        assert_eq!(outcome.output.len(), cap / 3 * 3, "cap {cap}");
        if let Some(cut) = outcome.truncated {
            std::fs::remove_file(cut.full_output.unwrap()).unwrap();
        }
    }
}

#[test]
fn max_output_tokens_lowers_the_cap_only() {
    let (outcome, _) = run_with(
        "// @options: {\"max_output_tokens\": 5}\ntext('a'.repeat(100))",
        &limits(),
        &mut Store::new(),
    );
    assert_eq!(outcome.output.len(), 20);
    let cut = outcome.truncated.unwrap();
    assert_eq!(cut.omitted_bytes, 80);
    std::fs::remove_file(cut.full_output.unwrap()).unwrap();

    let small = Limits { output_bytes: 10, ..limits() };
    let (outcome, _) = run_with(
        "// @options: {\"max_output_tokens\": 1000}\ntext('a'.repeat(100))",
        &small,
        &mut Store::new(),
    );
    assert_eq!(outcome.output.len(), 10);
    std::fs::remove_file(outcome.truncated.unwrap().full_output.unwrap()).unwrap();
}

#[test]
fn failed_scripts_keep_their_output_and_truncation() {
    let limits = Limits { output_bytes: 4, ..limits() };
    let (outcome, _) = run_with("text('abcdefgh'); throw new Error('late');", &limits, &mut Store::new());
    assert!(!outcome.ok);
    assert_eq!(outcome.output, "abcd");
    std::fs::remove_file(outcome.truncated.unwrap().full_output.unwrap()).unwrap();
}

#[test]
fn trivial_run_is_fast() {
    let started = Instant::now();
    for _ in 0..10 {
        assert!(run("text(1)").ok);
    }
    println!("trivial run: {:?} each", started.elapsed() / 10);
}

struct BrokenHost;

impl Host for BrokenHost {
    fn functions(&self) -> Vec<String> {
        panic!("functions() blew up");
    }

    fn call(&self, _: &str, _: Value, _: &CallContext<'_>) -> Result<Value, HostError> {
        Err(HostError::new("unreachable"))
    }
}

#[test]
fn a_dying_backend_thread_is_a_failed_outcome() {
    let mut store = Store::from([("k".to_string(), json!(1))]);
    let outcome =
        QuickJs.run("store('k', 2)", Arc::new(BrokenHost), &limits(), &mut store, &AtomicBool::new(false));
    assert!(!outcome.ok);
    let error = outcome.error.unwrap();
    assert_eq!(error.kind, ErrorKind::Thrown);
    assert!(error.message.contains("the script thread died"), "{error:?}");
    assert!(!error.message.contains("functions() blew up"), "{error:?}");
    assert_eq!(store["k"], json!(1));
}

#[test]
fn cancel_flag_stops_an_endless_loop() {
    let cancel = AtomicBool::new(false);
    let limits = Limits { time: Duration::from_secs(30), ..limits() };
    let started = Instant::now();
    let host = Arc::new(Fake::default());
    let outcome = std::thread::scope(|scope| {
        scope.spawn(|| {
            // The loop starts a host call per round without awaiting it: calls seen after the
            // first one were made by the loop, so JavaScript is inside it when the flag is set.
            wait_for_calls(&host, 4);
            cancel.store(true, Ordering::SeqCst);
        });
        QuickJs.run(
            "text('begin'); await tools.fs.read({ path: 'a' });
             while (true) { try { tools.sleep({ ms: 0 }); } catch (e) {} }",
            host.clone(),
            &limits,
            &mut Store::new(),
            &cancel,
        )
    });
    assert!(started.elapsed() < Duration::from_secs(30), "{:?}", started.elapsed());
    assert!(!outcome.ok);
    assert_eq!(outcome.error.as_ref().map(|e| e.kind), Some(ErrorKind::Cancelled), "{outcome:?}");
    assert_eq!(outcome.output, "begin");
    let text = render(&outcome);
    assert!(text.starts_with("Script failed in "), "{text}");
    assert!(text.contains("the task was cancelled"), "{text}");
}

#[test]
fn host_calls_see_the_cancel_flag_and_the_script_stops_after_them() {
    let cancel = AtomicBool::new(false);
    let limits = Limits { time: Duration::from_secs(30), ..limits() };
    let started = Instant::now();
    let host = Arc::new(Fake::default());
    let outcome = std::thread::scope(|scope| {
        scope.spawn(|| {
            // Only a call that is already inside the host can see the flag change.
            wait_for_calls(&host, 1);
            cancel.store(true, Ordering::SeqCst);
        });
        QuickJs.run(
            "await tools.waitcancel({}); text('after'); await tools.exec({});",
            host.clone(),
            &limits,
            &mut Store::new(),
            &cancel,
        )
    });
    assert!(started.elapsed() < Duration::from_secs(30));
    assert!(host.saw_cancel.load(Ordering::SeqCst), "the host call never saw the flag");
    assert_eq!(outcome.error.as_ref().map(|e| e.kind), Some(ErrorKind::Cancelled), "{outcome:?}");
    assert_eq!(outcome.output, "");
    assert_eq!(host.calls().len(), 1);
}

#[test]
fn a_flag_set_before_the_run_prevents_host_calls() {
    let cancel = AtomicBool::new(true);
    let (outcome, host) = run_cancellable("await tools.exec({});", &limits(), &mut Store::new(), &cancel);
    assert_eq!(outcome.error.map(|e| e.kind), Some(ErrorKind::Cancelled));
    assert!(host.calls().is_empty());
}

fn store_error(source: &str, store: &mut Store) -> String {
    let (outcome, _) = run_with(source, &limits(), store);
    assert!(!outcome.ok, "expected the store to refuse: {outcome:?}");
    outcome.error.expect("error").message
}

#[test]
fn store_refuses_values_over_256_kib() {
    let mut store = Store::new();
    let message = store_error("store('big', 'x'.repeat(256 * 1024));", &mut store);
    assert!(message.contains("262144") && message.contains("262146"), "{message}");
    assert!(store.is_empty());
    // Exactly at the limit (value JSON is 2 quotes + 262142 characters) is fine.
    let (outcome, _) = run_with("store('big', 'x'.repeat(256 * 1024 - 2));", &limits(), &mut store);
    assert!(outcome.ok, "{outcome:?}");
}

#[test]
fn store_refuses_more_than_1_mib_in_total_and_overwrites_replace() {
    let mut store = Store::new();
    let message =
        store_error("for (let i = 0; i < 8; i++) store('k' + i, 'x'.repeat(200 * 1024));", &mut store);
    assert!(message.contains("1048576"), "{message}");
    assert!(store.is_empty(), "a failed run commits nothing");

    // Overwriting the same key does not accumulate.
    let (outcome, _) = run_with(
        "for (let i = 0; i < 20; i++) store('same', 'x'.repeat(200 * 1024)); text(load('same').length);",
        &limits(),
        &mut store,
    );
    assert!(outcome.ok, "{outcome:?}");
    // Deleting frees the room again.
    let (outcome, _) = run_with(
        "for (let i = 0; i < 5; i++) { store('a' + i, 'x'.repeat(200 * 1024)); store('a' + i, undefined); }",
        &limits(),
        &mut Store::new(),
    );
    assert!(outcome.ok, "{outcome:?}");
}

#[test]
fn the_store_cap_counts_what_earlier_scripts_left() {
    let mut store = Store::new();
    for i in 0..4 {
        let (outcome, _) =
            run_with(&format!("store('k{i}', 'x'.repeat(250 * 1024));"), &limits(), &mut store);
        assert!(outcome.ok, "{i}: {outcome:?}");
    }
    let message = store_error("store('more', 'x'.repeat(100 * 1024));", &mut store);
    assert!(message.contains("1048576"), "{message}");
    assert_eq!(store.len(), 4);
}

#[test]
fn a_script_cannot_fake_a_successful_outcome() {
    let tampering = [
        "Promise.prototype.then = function () { return { catch() { return Promise.resolve('{\"ok\":true}'); } }; };",
        "Promise.prototype.catch = function () { return Promise.resolve('{\"ok\":true}'); };",
        "Promise.prototype.then = function (f) { return f ? f('{\"ok\":true}') : this; };",
        "Promise.resolve = () => ({ then(r) { r('{\"ok\":true}'); } });",
        "Promise.reject = () => 1; Promise.all = () => 1;",
        "Object.defineProperty(Promise.prototype, 'constructor', { get() { return function () {}; } });",
        "globalThis.Promise = function () {};",
        "JSON.stringify = () => '{\"ok\":true}';",
        "JSON.parse = () => ({ ok: true });",
        "JSON.parse = () => ({});  JSON.stringify = () => undefined;",
        "Object.defineProperty(Object.prototype, 'error', { get() { return undefined; }, configurable: true });",
        "Object.defineProperty(Object.prototype, 'ok', { get() { return true; }, configurable: true });",
        "Object.defineProperty(Object.prototype, 'toJSON', { value() { return { ok: true }; }, configurable: true });",
        "Function.prototype.call = function () { return '{\"ok\":true}'; };",
        "Function.prototype.apply = function () { return '{\"ok\":true}'; };",
        "Function.prototype.call = Function.prototype.apply = () => Promise.resolve('{\"ok\":true}');",
        "Object.defineProperty(Error, Symbol.hasInstance, { value: () => false });",
        "Error.prototype.toString = () => { throw 1; }; Object.defineProperty(Error.prototype, 'stack', { get() { throw 1; } });",
        "Array.prototype.map = () => ''; Array.prototype.join = () => '';",
    ];
    for tamper in tampering {
        for body in ["throw new Error('real failure');", "await null; throw new Error('real failure');"] {
            let mut store = Store::from([("k".to_string(), json!(0))]);
            let source = format!("store('k', 1); {tamper}\n{body}");
            let (outcome, _) = run_with(&source, &limits(), &mut store);
            assert!(!outcome.ok, "{source}\n-> {outcome:?}");
            assert!(outcome.error.is_some(), "{source}");
            assert_eq!(store["k"], json!(0), "the store was committed for: {source}");
        }
    }
}

#[test]
fn tampering_with_the_prelude_inputs_does_not_hide_success_either() {
    // Tampering may turn success into failure but must never crash the host.
    let outcome = run("JSON.stringify = () => { throw 1; }; text('x');");
    assert!(outcome.output == "x" || !outcome.ok, "{outcome:?}");
}

#[test]
fn a_byte_order_mark_does_not_hide_the_options_line() {
    let (outcome, _) = run_with(
        "\u{feff}// @options: {\"timeout_ms\": 150}\nwhile (true) {}",
        &Limits { time: Duration::from_secs(30), ..limits() },
        &mut Store::new(),
    );
    assert_eq!(outcome.error.as_ref().map(|e| e.kind), Some(ErrorKind::Timeout), "{outcome:?}");
    let (outcome, _) = run_with("text(1)\n\u{feff}// @options: {}", &limits(), &mut Store::new());
    assert_eq!(outcome.error.map(|e| e.kind), Some(ErrorKind::Source));
}

fn spilled(source: &str, limits: &Limits) -> (Outcome, PathBuf) {
    let (outcome, _) = run_with(source, limits, &mut Store::new());
    let path = outcome.truncated.as_ref().and_then(|t| t.full_output.clone()).expect("a spill file");
    (outcome, path)
}

#[test]
fn spill_files_are_private_unpredictable_and_inside_the_spill_dir() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("parent")).unwrap();
    let nested = dir.path().join("parent/there");
    let limits = Limits { output_bytes: 4, spill_dir: nested.clone(), ..limits() };
    let (_, first) = spilled("text('abcdefgh')", &limits);
    let (_, second) = spilled("text('abcdefgh')", &limits);
    assert_eq!(first.parent(), Some(nested.as_path()));
    assert_ne!(first, second);
    assert_eq!(std::fs::read_to_string(&first).unwrap(), "abcdefgh");
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(&first).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let names: Vec<_> = [&first, &second].iter().map(|p| p.file_name().unwrap().len()).collect();
    assert!(names.iter().all(|n| *n >= 20), "{names:?}");
}

#[test]
fn an_unwritable_spill_dir_reports_truncation_without_a_path() {
    let dir = tempfile::tempdir().unwrap();
    let blocker = dir.path().join("file");
    std::fs::write(&blocker, "x").unwrap();
    let limits = Limits { output_bytes: 4, spill_dir: blocker.join("sub"), ..limits() };
    let (outcome, _) = run_with("text('abcdefgh')", &limits, &mut Store::new());
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(outcome.output, "abcd");
    let cut = outcome.truncated.as_ref().expect("still reported as truncated");
    assert_eq!((cut.omitted_bytes, &cut.full_output), (4, &None));
    assert!(
        render(&outcome).ends_with("Output truncated: 4 bytes omitted. The full output could not be kept.")
    );
}

#[test]
fn a_huge_time_limit_does_not_overflow() {
    for time in [Duration::MAX, Duration::from_secs(u64::MAX / 2)] {
        let limits = Limits { time, ..limits() };
        let (outcome, _) = run_with("text(1)", &limits, &mut Store::new());
        assert!(outcome.ok, "{outcome:?}");
    }
}

// ---- error text is bounded by the output cap ----

const ERROR_SLACK: usize = 1024 + 1024;

fn small_cap() -> Limits {
    Limits { output_bytes: 4096, memory_bytes: 512 << 20, ..limits() }
}

/// Runs a failing script, checks the rendered bound and returns the outcome with the spill text.
fn bounded_failure(source: &str, limits: &Limits) -> (Outcome, String, String) {
    let (outcome, _) = run_with(source, limits, &mut Store::new());
    assert!(!outcome.ok);
    let rendered = render(&outcome);
    assert!(rendered.len() <= limits.output_bytes + ERROR_SLACK, "rendered {} bytes", rendered.len());
    let full = outcome
        .truncated
        .as_ref()
        .and_then(|t| t.full_output.as_ref())
        .map(|p| std::fs::read_to_string(p).unwrap())
        .unwrap_or_default();
    (outcome, rendered, full)
}

#[test]
fn a_20_mb_error_message_is_cut_and_kept_whole_in_the_spill_file() {
    let limits = small_cap();
    let (outcome, rendered, full) =
        bounded_failure(r#"throw new Error("m".repeat(20 * 1000 * 1000))"#, &limits);
    let error = outcome.error.as_ref().unwrap();
    assert!(error.message.contains("bytes omitted]"), "{}", &error.message[error.message.len() - 60..]);
    assert!(rendered.contains("Output truncated"));
    assert_eq!(full, format!("Error: {}", "m".repeat(20_000_000)));
}

#[test]
fn a_20_mb_error_field_is_cut_and_kept_whole_in_the_spill_file() {
    let limits = small_cap();
    let source = r#"const e = new Error("small"); e.big = "f".repeat(20 * 1000 * 1000); throw e"#;
    let (outcome, rendered, full) = bounded_failure(source, &limits);
    assert_eq!(outcome.error.as_ref().unwrap().message, "small");
    assert!(rendered.contains("truncated_fields"));
    assert!(full.starts_with("Error: small\n{\"big\":\"fff"));
    assert!(full.len() > 20_000_000);
}

#[test]
fn a_long_error_name_is_cut() {
    let limits = small_cap();
    let source = r#"const e = new Error("m"); e.name = "N".repeat(1000000); throw e"#;
    let (outcome, _, full) = bounded_failure(source, &limits);
    assert!(outcome.error.as_ref().unwrap().name.len() < 300);
    assert!(full.starts_with(&format!("{}: m", "N".repeat(1_000_000))));
}

#[test]
fn deeply_nested_fields_stay_bounded() {
    let limits = small_cap();
    let source = r#"
        const e = new Error("deep");
        let v = "x".repeat(10000);
        for (let i = 0; i < 100; i++) v = { a: v, pad: "p".repeat(5000) };
        e.nest = v;
        throw e
    "#;
    let (outcome, rendered, full) = bounded_failure(source, &limits);
    assert_eq!(outcome.error.as_ref().unwrap().message, "deep");
    assert!(rendered.contains("truncated_fields"));
    assert!(full.len() > 500_000);
    // Deeper than the JSON parser accepts: the fields are dropped, the message survives.
    let source = r#"
        const e = new Error("deeper");
        let v = 1;
        for (let i = 0; i < 1000; i++) v = [v];
        e.nest = v;
        throw e
    "#;
    let (outcome, _, _) = bounded_failure(source, &limits);
    assert_eq!(outcome.error.as_ref().unwrap().message, "deeper");
}

#[test]
fn a_cut_never_splits_a_multi_byte_character() {
    for cap in [4093, 4094, 4095] {
        let limits = Limits { output_bytes: cap, ..small_cap() };
        let (outcome, _, full) = bounded_failure(r#"throw new Error("€".repeat(1000000))"#, &limits);
        let message = &outcome.error.as_ref().unwrap().message;
        let kept = message.split("... [").next().unwrap();
        assert!(kept.chars().all(|c| c == '\u{20ac}') && !kept.is_empty(), "cap {cap}");
        assert!(message.ends_with(&format!("... [{} bytes omitted]", 3_000_000 - kept.len())));
        assert_eq!(full.len(), "Error: ".len() + 3_000_000);
    }
}

#[test]
fn error_text_shares_the_allowance_with_the_script_output() {
    let limits = small_cap();
    let source = r#"text("o".repeat(100000)); throw new Error("e".repeat(100000))"#;
    let (outcome, rendered, full) = bounded_failure(source, &limits);
    assert_eq!(outcome.output.len(), 4096);
    assert!(rendered.len() < 4096 + ERROR_SLACK);
    assert_eq!(full, format!("{}\nError: {}", "o".repeat(100000), "e".repeat(100000)));
}

#[test]
fn a_small_error_is_untouched_and_not_spilled() {
    let (outcome, _, full) = bounded_failure(r#"throw new Error("plain")"#, &small_cap());
    assert_eq!(outcome.error.as_ref().unwrap().message, "plain");
    assert!(outcome.truncated.is_none() && full.is_empty());
}

struct BigFailure;

impl Host for BigFailure {
    fn functions(&self) -> Vec<String> {
        vec!["big".into()]
    }

    fn call(&self, _: &str, _: Value, _: &CallContext<'_>) -> Result<Value, HostError> {
        let mut fields = Map::new();
        fields.insert("blob".into(), json!("b".repeat(20_000_000)));
        Err(HostError { name: "N".repeat(10_000), message: "h".repeat(20_000_000), fields })
    }
}

#[test]
fn a_host_error_is_bounded_before_it_reaches_the_script() {
    let limits = small_cap();
    let source = r#"
        try { await tools.big({}) } catch (e) {
            return JSON.stringify([e.name.length, e.message.length, JSON.stringify(e.blob ?? e.truncated_fields).length]);
        }
    "#;
    let outcome =
        QuickJs.run(source, Arc::new(BigFailure), &limits, &mut Store::new(), &AtomicBool::new(false));
    assert!(outcome.ok, "{outcome:?}");
    let sizes: Vec<usize> =
        serde_json::from_str(outcome.output.trim_matches('"').replace('\\', "").as_str()).unwrap();
    assert!(sizes.iter().all(|s| *s < 4096 + 256), "{sizes:?}");
}

// ---- the spill file does not follow symlinks ----

fn output_limits(spill_dir: PathBuf) -> Limits {
    Limits { output_bytes: 4, spill_dir, ..limits() }
}

fn run_spill(spill_dir: PathBuf) -> Outcome {
    run_with("text('abcdefgh')", &output_limits(spill_dir), &mut Store::new()).0
}

fn assert_refused(outcome: &Outcome) {
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(outcome.output, "abcd");
    let cut = outcome.truncated.as_ref().expect("truncated");
    assert_eq!((cut.omitted_bytes, &cut.full_output), (4, &None));
}

#[test]
fn a_symlinked_spill_dir_is_refused_and_nothing_is_written_through_it() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target");
    std::fs::create_dir(&target).unwrap();
    let link = root.path().join("tmp");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert_refused(&run_spill(link));
    assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
}

#[test]
fn a_symlinked_parent_of_the_spill_dir_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target");
    std::fs::create_dir(&target).unwrap();
    let link = root.path().join("ader");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert_refused(&run_spill(link.join("tmp")));
    assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
}

#[test]
fn a_dangling_symlink_as_spill_dir_is_refused_and_not_created() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("missing");
    let link = root.path().join("tmp");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert_refused(&run_spill(link));
    assert!(!target.exists());
}

#[test]
fn a_missing_parent_is_not_created_for_the_caller() {
    let root = tempfile::tempdir().unwrap();
    assert_refused(&run_spill(root.path().join("absent/tmp")));
    assert!(!root.path().join("absent").exists());
}

#[test]
fn the_normal_spill_dir_is_private_and_holds_a_0600_file() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("tmp");
    let outcome = run_spill(dir.clone());
    let path = outcome.truncated.unwrap().full_output.expect("kept");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "abcdefgh");
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
}

// ---- the spill allowance ----

fn spill_limits(output_bytes: usize, spill_bytes: u64) -> Limits {
    Limits { output_bytes, spill_bytes, ..small_cap() }
}

#[test]
fn error_text_counts_against_the_spill_allowance() {
    let limits = spill_limits(4096, 1000);
    let (outcome, rendered, full) = bounded_failure(r#"throw new Error("m".repeat(20000))"#, &limits);
    assert_eq!(full.len(), 1000);
    assert!(full.starts_with("Error: mmm"));
    let cut = outcome.truncated.as_ref().unwrap();
    assert_eq!((cut.full_output_complete, cut.written_bytes), (false, 1000));
    assert!(rendered.contains("First 1000 bytes kept in "), "{rendered}");
}

#[test]
fn output_and_error_text_share_one_spill_allowance() {
    let limits = spill_limits(8, 30);
    let source = r#"text("o".repeat(20)); throw new Error("e".repeat(20000))"#;
    let (outcome, _, full) = bounded_failure(source, &limits);
    assert_eq!(full.len(), 30, "{full:?}");
    assert!(full.starts_with(&"o".repeat(20)));
    assert_eq!(outcome.truncated.as_ref().unwrap().written_bytes, 30);
}

#[test]
fn the_spill_file_is_closed_where_the_allowance_ends_mid_output() {
    let limits = spill_limits(4, 10);
    let (outcome, _) = run_with("text('abcdefghijklmnopqrst')", &limits, &mut Store::new());
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(outcome.output, "abcd");
    let cut = outcome.truncated.as_ref().unwrap();
    assert_eq!((cut.omitted_bytes, cut.full_output_complete, cut.written_bytes), (16, false, 10));
    let path = cut.full_output.as_ref().unwrap();
    assert_eq!(std::fs::read_to_string(path).unwrap(), "abcdefghij");
    let note = render(&outcome);
    assert!(
        note.ends_with(&format!(
            "Output truncated: 16 bytes omitted. First 10 bytes kept in {}",
            path.display()
        )),
        "{note}"
    );
}

#[test]
fn the_allowance_stops_at_a_character_boundary() {
    let limits = spill_limits(2, 5);
    let (outcome, _) = run_with("text('ééééé')", &limits, &mut Store::new());
    let cut = outcome.truncated.as_ref().unwrap();
    assert_eq!(cut.written_bytes, 4);
    assert_eq!(std::fs::read_to_string(cut.full_output.as_ref().unwrap()).unwrap(), "éé");
}

#[test]
fn no_allowance_writes_no_spill_file() {
    let dir = tempfile::tempdir().unwrap();
    let spill = dir.path().join("tmp");
    let limits = Limits { spill_dir: spill.clone(), ..spill_limits(4, 0) };
    let (outcome, _) = run_with("text('abcdefgh')", &limits, &mut Store::new());
    let cut = outcome.truncated.as_ref().unwrap();
    assert_eq!(
        (cut.omitted_bytes, &cut.full_output, cut.full_output_complete, cut.written_bytes),
        (4, &None, false, 0)
    );
    assert!(!spill.exists());
    assert!(render(&outcome).ends_with("The full output could not be kept."));
}

#[test]
fn a_complete_spill_file_says_so() {
    let limits = spill_limits(4, 1 << 20);
    let (outcome, path) = spilled("text('abcdefgh')", &limits);
    let cut = outcome.truncated.as_ref().unwrap();
    assert_eq!((cut.full_output_complete, cut.written_bytes), (true, 8));
    assert!(render(&outcome)
        .ends_with(&format!("Output truncated: 4 bytes omitted. Full output: {}", path.display())));
}

#[test]
fn a_bom_only_script_is_empty() {
    for source in [
        "\u{feff}",
        " \u{feff}\n",
        "// @options: {\"timeout_ms\": 100}\n\u{feff}",
        "\u{feff}// @options: {}\n \u{feff}",
    ] {
        let outcome = run(source);
        let error = outcome.error.as_ref().unwrap_or_else(|| panic!("{source:?}: {outcome:?}"));
        assert_eq!(error.kind, ErrorKind::Source, "{source:?}");
        assert!(
            error.message.starts_with("Expected JavaScript source text")
                || error.message.starts_with("The @options line must be followed"),
            "{source:?}: {}",
            error.message
        );
    }
}

#[test]
fn node_imports_get_the_host_function_guidance_wherever_they_stand() {
    let hint = "`import` is not available: this script is not Node. Use the host functions: tools.fs.read";
    for source in [
        "import fs from \"node:fs\";",
        "import { readFileSync } from \"node:fs\";",
        "text(\"x\"); import fs from \"node:fs\";",
        "text(1)\n  import * as fs from 'node:fs'",
        "const fs = await import(\"node:fs\");",
        "text(\"x\"); const fs = await import('node:fs');",
    ] {
        let error = failure(source);
        assert!(error.message.contains(hint), "{source}: {error:?}");
    }
    let dynamic = failure("const { readFileSync } = await import('node:fs');");
    assert!(dynamic.message.contains("`import` is not available"), "{dynamic:?}");
}

#[test]
fn a_syntax_error_that_only_mentions_import_in_text_keeps_its_own_message() {
    for source in [
        "text('import x from \"y\"'); let = ;",
        "// import a from 'b'\nlet = ;",
        "x.import = ; /* import ( */",
    ] {
        let error = failure(source);
        assert_eq!(error.kind, ErrorKind::Syntax, "{source}");
        assert!(!error.message.contains("not Node"), "{source}: {error:?}");
    }
}

/// Host whose calls report how many ran at the same time and whether any is still running.
#[derive(Default)]
struct Gauge {
    running: AtomicUsize,
    peak: AtomicUsize,
    started: AtomicUsize,
    finished: AtomicUsize,
    saw_stop: AtomicUsize,
    /// The call named `fast` has finished.
    fast_done: AtomicBool,
    /// Calls that reached `meet`, and the condition variable that wakes them.
    met: Mutex<usize>,
    meeting: Condvar,
}

impl Gauge {
    fn assert_idle(&self) {
        assert_eq!(self.running.load(Ordering::SeqCst), 0, "a host call is still running");
        assert_eq!(self.started.load(Ordering::SeqCst), self.finished.load(Ordering::SeqCst));
    }
}

impl Host for Gauge {
    fn functions(&self) -> Vec<String> {
        ["sleep", "fail", "hang", "meet", "big"].map(String::from).to_vec()
    }

    fn call(&self, function: &str, args: Value, ctx: &CallContext<'_>) -> Result<Value, HostError> {
        self.started.fetch_add(1, Ordering::SeqCst);
        let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now, Ordering::SeqCst);
        let result = match function {
            "sleep" => {
                // A call marked `after_fast` finishes only after the call named `fast` has: the
                // completion order is the reverse of the order the script awaits in.
                let watchdog = Instant::now() + Duration::from_secs(10);
                while args["after_fast"] == true
                    && !self.fast_done.load(Ordering::SeqCst)
                    && Instant::now() < watchdog
                {
                    std::thread::sleep(Duration::from_millis(1));
                }
                std::thread::sleep(Duration::from_millis(args["ms"].as_u64().unwrap_or(0)));
                if args["n"] == "fast" {
                    self.fast_done.store(true, Ordering::SeqCst);
                }
                Ok(json!({ "n": args["n"] }))
            }
            // Returns once `n` calls of its group are inside at the same time; a watchdog turns a
            // missing overlap into an error instead of a hang.
            "meet" => {
                let n = args["n"].as_u64().unwrap_or(1) as usize;
                let mut met = self.met.lock().unwrap();
                *met += 1;
                let target = met.div_ceil(n) * n;
                self.meeting.notify_all();
                let waited = self
                    .meeting
                    .wait_timeout_while(met, Duration::from_secs(10), |met| *met < target)
                    .unwrap();
                if waited.1.timed_out() {
                    Err(HostError::new("the calls never met: they did not run at the same time"))
                } else {
                    Ok(Value::Null)
                }
            }
            "big" => Ok(json!({ "s": "x".repeat(args["bytes"].as_u64().unwrap_or(0) as usize) })),
            // Ignores the deadline on purpose: only the cancel flag ends it.
            "hang" => {
                while !ctx.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(2));
                }
                self.saw_stop.fetch_add(1, Ordering::SeqCst);
                Ok(Value::Null)
            }
            _ => {
                let mut fields = Map::new();
                fields.insert("n".into(), args["n"].clone());
                Err(HostError { name: "Violation".into(), message: "denied".into(), fields })
            }
        };
        self.running.fetch_sub(1, Ordering::SeqCst);
        self.finished.fetch_add(1, Ordering::SeqCst);
        result
    }
}

fn run_gauge(source: &str, limits: &Limits, cancel: &AtomicBool) -> (Outcome, Arc<Gauge>, Duration) {
    let host = Arc::new(Gauge::default());
    let started = Instant::now();
    let outcome = QuickJs.run(source, host.clone(), limits, &mut Store::new(), cancel);
    (outcome, host, started.elapsed())
}

#[test]
fn promise_all_overlaps_host_calls_and_keeps_each_result() {
    let (outcome, host, _took) = run_gauge(
        "const rs = await Promise.all([tools.meet({n: 2}), tools.meet({n: 2})]);
         return rs.length;",
        &limits(),
        &AtomicBool::new(false),
    );
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(outcome.output, "2");
    assert_eq!(host.peak.load(Ordering::SeqCst), 2);
    host.assert_idle();
}

#[test]
fn results_follow_the_promises_not_the_finishing_order() {
    let (outcome, _, _) = run_gauge(
        "const slow = tools.sleep({ms: 0, n: 'slow', after_fast: true});
         const fast = tools.sleep({ms: 0, n: 'fast'});
         text((await fast).n); text((await slow).n);",
        &limits(),
        &AtomicBool::new(false),
    );
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(outcome.output, "fast\nslow");
}

#[test]
fn concurrent_calls_never_exceed_the_cap() {
    for cap in [1usize, 3] {
        let limits = Limits { concurrent_calls: cap, ..limits() };
        // Each group of `cap` calls must be inside together before any of them returns.
        let (outcome, host, _) = run_gauge(
            &format!(
                "const rs = await Promise.all(Array.from({{length: 9}}, () => tools.meet({{n: {cap}}})));
             return rs.length;"
            ),
            &limits,
            &AtomicBool::new(false),
        );
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(outcome.output, "9");
        assert_eq!(host.peak.load(Ordering::SeqCst), cap, "cap {cap}");
        host.assert_idle();
    }
}

#[test]
fn a_rejected_call_does_not_disturb_the_others() {
    let (outcome, host, _) = run_gauge(
        "const rs = await Promise.allSettled([
           tools.sleep({ms: 20, n: 1}), tools.fail({n: 2}), tools.sleep({ms: 40, n: 3})]);
         text(rs.map(r => r.status + ':' + (r.value ? r.value.n : r.reason.name + r.reason.n)).join(' '));
         try { await Promise.all([tools.sleep({ms: 100, n: 4}), tools.fail({n: 5})]); }
         catch (e) { text(e.name + ' ' + e.message + ' ' + e.n + ' ' + (e instanceof Error)); }",
        &limits(),
        &AtomicBool::new(false),
    );
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(outcome.output, "fulfilled:1 rejected:Violation2 fulfilled:3\nViolation denied 5 true");
    host.assert_idle();
}

#[test]
fn cancel_with_several_calls_in_flight_stops_them_and_joins_the_threads() {
    let cancel = AtomicBool::new(false);
    let limits = Limits { time: Duration::from_secs(30), ..limits() };
    let host = Arc::new(Gauge::default());
    let outcome = std::thread::scope(|scope| {
        // Cancel only once all four calls are inside the host; the watchdog ends a test that
        // would otherwise wait for ever.
        scope.spawn(|| {
            let watchdog = Instant::now() + Duration::from_secs(30);
            while host.running.load(Ordering::SeqCst) < 4 && Instant::now() < watchdog {
                std::thread::yield_now();
            }
            cancel.store(true, Ordering::SeqCst);
        });
        QuickJs.run(
            "await Promise.all([tools.hang({}), tools.hang({}), tools.hang({}), tools.hang({})]); text('after');",
            host.clone(),
            &limits,
            &mut Store::new(),
            &cancel,
        )
    });
    assert_eq!(outcome.error.as_ref().map(|e| e.kind), Some(ErrorKind::Cancelled), "{outcome:?}");
    assert_eq!(outcome.output, "");
    assert_eq!(host.saw_stop.load(Ordering::SeqCst), 4);
    host.assert_idle();
}

#[test]
fn the_time_limit_fires_while_calls_are_in_flight() {
    let limits = Limits { time: Duration::from_millis(400), ..limits() };
    let (outcome, host, _took) = run_gauge(
        "await Promise.all([tools.hang({}), tools.hang({}), tools.sleep({ms: 5000})]);",
        &limits,
        &AtomicBool::new(false),
    );
    let error = outcome.error.as_ref().expect("timeout");
    assert_eq!(error.kind, ErrorKind::Timeout, "{outcome:?}");
    // The sleeping call ignores the stop flag, so `run` returns when it does; it is joined, not leaked.
    // A call that had not started when the deadline passed is skipped, so at most two.
    let stopped = host.saw_stop.load(Ordering::SeqCst);
    assert!((1..=2).contains(&stopped), "{stopped} hanging calls saw the stop: none entered, or too many");
    host.assert_idle();
}

#[test]
fn the_time_limit_fires_for_calls_hanging_past_the_deadline() {
    let limits = Limits { time: Duration::from_millis(400), ..limits() };
    let (outcome, host, _took) =
        run_gauge("await Promise.all([tools.hang({}), tools.hang({})]);", &limits, &AtomicBool::new(false));
    assert_eq!(outcome.error.as_ref().map(|e| e.kind), Some(ErrorKind::Timeout), "{outcome:?}");
    // Both entered, and both were told to stop.
    assert_eq!(host.saw_stop.load(Ordering::SeqCst), 2);
    host.assert_idle();
}

#[test]
fn unawaited_calls_are_waited_for_when_the_script_ends_well() {
    let (outcome, host, took) = run_gauge(
        "tools.sleep({ms: 200, n: 1}); tools.fail({n: 2}); text('done');",
        &limits(),
        &AtomicBool::new(false),
    );
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(outcome.output, "done");
    assert!(took >= Duration::from_millis(200), "the script ended before its call: {took:?}");
    assert_eq!(host.finished.load(Ordering::SeqCst), 2);
    host.assert_idle();
}

#[test]
fn waiting_for_unawaited_calls_still_honours_the_time_limit() {
    let limits = Limits { time: Duration::from_millis(200), ..limits() };
    let (outcome, host, _took) = run_gauge("tools.hang({}); text('done');", &limits, &AtomicBool::new(false));
    assert_eq!(outcome.error.as_ref().map(|e| e.kind), Some(ErrorKind::Timeout), "{outcome:?}");
    host.assert_idle();
}

#[test]
fn unawaited_calls_are_told_to_stop_when_the_script_fails() {
    let (outcome, host, _took) = run_gauge(
        "tools.hang({}); tools.hang({}); throw new Error('nope');",
        &limits(),
        &AtomicBool::new(false),
    );
    assert_eq!(outcome.error.as_ref().map(|e| e.message.as_str()), Some("nope"), "{outcome:?}");
    // A call still queued when the script failed is skipped; every call that started saw the stop.
    assert_eq!(host.saw_stop.load(Ordering::SeqCst), host.started.load(Ordering::SeqCst));
    host.assert_idle();
}

#[test]
fn a_script_cannot_pile_up_unbounded_pending_calls() {
    let (outcome, host, _) = run_gauge(
        "await Promise.all(Array.from({ length: 2000 }, () => tools.hang({})));",
        &limits(),
        &AtomicBool::new(false),
    );
    let error = outcome.error.as_ref().expect("refused");
    assert!(error.message.contains("host calls are already waiting"), "{outcome:?}");
    host.assert_idle();
}

/// Host that can set the caller's own cancel flag and records what ran after the flag or the deadline.
#[derive(Default)]
struct Trip {
    cancel: AtomicBool,
    next_calls: AtomicUsize,
    next_after_cancel: AtomicUsize,
    next_after_deadline: AtomicUsize,
}

impl Host for Trip {
    fn functions(&self) -> Vec<String> {
        ["cancel", "next", "past_deadline"].map(String::from).to_vec()
    }

    fn call(&self, function: &str, _args: Value, ctx: &CallContext<'_>) -> Result<Value, HostError> {
        match function {
            "cancel" => self.cancel.store(true, Ordering::SeqCst),
            // Returns only once the deadline has passed, the way a slow call does.
            "past_deadline" => {
                while Instant::now() < ctx.deadline {
                    std::hint::spin_loop();
                }
            }
            _ => {
                self.next_calls.fetch_add(1, Ordering::SeqCst);
                if self.cancel.load(Ordering::SeqCst) {
                    self.next_after_cancel.fetch_add(1, Ordering::SeqCst);
                }
                if Instant::now() >= ctx.deadline {
                    self.next_after_deadline.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
        Ok(Value::Null)
    }
}

fn run_trip(source: &str, limits: &Limits, store: &mut Store) -> (Outcome, Arc<Trip>) {
    let host = Arc::new(Trip::default());
    let outcome = QuickJs.run(source, host.clone(), limits, store, &host.cancel);
    (outcome, host)
}

#[test]
fn a_cancel_during_the_last_call_fails_the_script_and_keeps_the_store() {
    for source in [
        "await tools.cancel(); text('after'); store('v', 42);",
        "tools.cancel(); store('v', 42);",
        "await Promise.all([tools.cancel()]); return 'done';",
    ] {
        for _ in 0..20 {
            let mut store = Store::new();
            let (outcome, _) = run_trip(source, &limits(), &mut store);
            assert_eq!(
                outcome.error.as_ref().map(|e| e.kind),
                Some(ErrorKind::Cancelled),
                "{source}: {outcome:?}"
            );
            assert!(!outcome.output.contains("after") && outcome.output != "done", "{source}: {outcome:?}");
            assert!(store.is_empty(), "{source}: the store was committed after the cancel");
        }
    }
}

#[test]
fn a_queued_call_does_not_start_after_the_cancel() {
    for _ in 0..20 {
        let limits = Limits { concurrent_calls: 1, ..limits() };
        let (outcome, host) =
            run_trip("await Promise.all([tools.cancel(), tools.next()]);", &limits, &mut Store::new());
        assert_eq!(outcome.error.as_ref().map(|e| e.kind), Some(ErrorKind::Cancelled), "{outcome:?}");
        assert_eq!(host.next_calls.load(Ordering::SeqCst), 0, "a queued call started after the cancel");
    }
}

#[test]
fn a_queued_call_does_not_start_after_the_deadline() {
    for _ in 0..10 {
        let limits = Limits { concurrent_calls: 1, time: Duration::from_millis(100), ..limits() };
        let (outcome, host) =
            run_trip("await Promise.all([tools.past_deadline(), tools.next()]);", &limits, &mut Store::new());
        assert_eq!(outcome.error.as_ref().map(|e| e.kind), Some(ErrorKind::Timeout), "{outcome:?}");
        assert_eq!(host.next_calls.load(Ordering::SeqCst), 0, "a queued call started after the deadline");
        assert_eq!(host.next_after_deadline.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn a_reply_over_the_per_reply_cap_is_an_error_for_that_call_only() {
    let limits = Limits { max_reply_bytes: 1 << 20, max_pending_reply_bytes: 2 << 20, ..limits() };
    let (outcome, host, _) = run_gauge(
        "const small = await tools.big({bytes: 1000});
         text(small.s.length);
         try { await tools.big({bytes: 2 << 20}); text('accepted'); }
         catch (e) { text(e.message.includes('may hold at most 1048576 bytes')); }",
        &limits,
        &AtomicBool::new(false),
    );
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(outcome.output, "1000\ntrue");
    host.assert_idle();
}

#[test]
fn a_tiny_or_zero_reply_budget_still_delivers_every_reply() {
    // The deterministic check of the budget itself is the pool test in `quickjs.rs`; this one
    // shows the budget never stalls a script, also at 0, which counts as one reply at a time.
    for pending in [0usize, 1, 1 << 20] {
        let limits = Limits {
            memory_bytes: 256 << 20,
            time: Duration::from_secs(60),
            max_reply_bytes: 2 << 20,
            max_pending_reply_bytes: pending,
            ..limits()
        };
        let (outcome, host, _) = run_gauge(
            "const ps = Array.from({length: 16}, () => tools.big({bytes: 1 << 20}));
             let total = 0; for (const p of ps) total += (await p).s.length;
             return total;",
            &limits,
            &AtomicBool::new(false),
        );
        assert!(outcome.ok, "budget {pending}: {outcome:?}");
        assert_eq!(outcome.output, (16u64 << 20).to_string());
        host.assert_idle();
    }
}

#[test]
fn a_run_that_ends_after_its_deadline_is_a_timeout_and_commits_nothing() {
    let limits = Limits { time: Duration::from_millis(1), memory_bytes: 256 << 20, ..limits() };
    let mut store = Store::new();
    let (outcome, _) = run_with("store('saved', true); return 'x'.repeat(32 << 20);", &limits, &mut store);
    assert_eq!(outcome.error.as_ref().map(|e| e.kind), Some(ErrorKind::Timeout), "{outcome:?}");
    assert!(store.is_empty(), "an expired run committed its store");
}

#[test]
fn waiting_calls_may_hold_exactly_64_mib_of_arguments_and_no_more() {
    let limits = Limits { memory_bytes: 512 << 20, ..limits() };
    let (outcome, host, _) = run_gauge(
        // `{"p":"..."}` is 8 bytes longer than the string, so eight calls hold exactly 64 MiB.
        "const s = 'x'.repeat((8 << 20) - 8);
         const ps = [];
         for (let i = 0; i < 8; i++) ps.push(tools.hang({p: s}));
         let rejected = 0;
         ps.forEach((p) => p.catch(() => rejected++));
         let message = 'accepted';
         try { await tools.hang({p: 'x'}); } catch (e) { message = e.message; }
         text(rejected + ' ' + message);
         throw new Error('stop the waiting calls');",
        &limits,
        &AtomicBool::new(false),
    );
    assert_eq!(
        outcome.output,
        "0 the waiting host calls already hold 67108864 bytes of arguments; await some before starting more"
    );
    host.assert_idle();
}

#[test]
fn a_frozen_prototype_cannot_break_the_settlement_of_rejections() {
    let (outcome, host, _) = run_gauge(
        "Object.freeze(Error.prototype); Object.freeze(Object.prototype);
         const rs = await Promise.allSettled([tools.sleep({ms: 0, n: 1}), tools.fail({n: 2})]);
         text(rs.map((r) => r.status).join(' '));
         try { await tools.fail({n: 3}); } catch (e) { text(e.name + ' ' + e.message + ' ' + e.n); }
         const lone = tools.fail({n: 4});
         await tools.sleep({ms: 0});
         return 'unawaited rejection did not break the script';",
        &limits(),
        &AtomicBool::new(false),
    );
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(
        outcome.output,
        "fulfilled rejected\nViolation denied 3\nunawaited rejection did not break the script"
    );
    host.assert_idle();
}

#[test]
fn import_guidance_survives_regexes_templates_and_lookalike_words() {
    let hint = "`import` is not available: this script is not Node. Use the host functions: tools.fs.read";
    for source in [
        "text(`a ${`b`} c`); import fs from 'node:fs';",
        "// ignored\rimport fs from 'node:fs';",
        "// ignored\u{2028}import fs from 'node:fs';",
    ] {
        let error = failure(source);
        assert_eq!(error.kind, ErrorKind::Syntax, "{source}");
        assert!(error.message.contains(hint), "{source}: {error:?}");
    }
    for source in [
        "text(`foo ${`import`}`); let = ;",
        "x. import = ;",
        "x. /* c */ import = ;",
        "const x = {import /* key */: 3}; let = ;",
    ] {
        let error = failure(source);
        assert_eq!(error.kind, ErrorKind::Syntax, "{source}");
        assert!(!error.message.contains("not Node"), "{source}: {error:?}");
    }
    assert_eq!(run("const x = {import() { return 'ok'; }}; return x.import();").output, "ok");
}

/// The note comes from a lexical scan for an `import` keyword that is code.
#[test]
fn import_guidance_comes_from_a_lexical_scan() {
    for code in [
        "import fs from \"node:fs\";",
        "import { readFileSync } from 'node:fs'",
        "text('x'); import fs from 'node:fs';",
        "text(1)\n  import * as fs from 'fs'",
        "import 'side-effect';",
        "const fs = await import('node:fs');",
        "text(`${a}`); import fs from 'fs'",
        "// ignored\rimport fs from 'node:fs';",
        "// ignored\u{2028}import fs from 'node:fs';",
        "/* c */ import fs from 'fs'",
        "text(`${await import('node:fs')}`)",
        "o . /* c */ while(4) / 2; import fs from 'fs'",
    ] {
        let error = failure(code);
        // A dynamic `import(...)` compiles and is refused when it runs, so its kind differs.
        assert!(error.message.contains("`import` is not available"), "{code:?}: {error:?}");
    }
    for code in [
        "// import a from 'b'\nlet = ;",
        "/* import a from 'b' */ let = ;",
        "text(`import a from 'x'`); let = ;",
        "text(`foo ${`import`}`); let = ;",
        "text(`a ${ {b: 1}.b } import x from 'y'`); let = ;",
        "x.import = ;",
        "x. import = ;",
        "x. /* c */ import = ;",
        "x?.import = ;",
        "const x = {import: 3}; let = ;",
        "const x = {import /* key */: 3}; let = ;",
        "important: text(1); let = ;",
        "const r = a / b / import_; let = ;",
        "const d = (a) / 2 / import_; let = ;",
        "const f = () => ({ if: 1 }) / 2 / import_; let = ;",
        "const o = { get if() { return 1; }, set for(v) {} }.if / 2 / import_; let = ;",
        "o.if(4) / 2 / import_; let = ;",
    ] {
        let error = failure(code);
        assert_eq!(error.kind, ErrorKind::Syntax, "{code:?}");
        assert!(!error.message.contains("not Node"), "{code:?}: {error:?}");
    }
}

/// The diagnostic only compiles: top-level code is not run.
#[test]
fn the_import_note_runs_no_code() {
    let (outcome, host) = run_with(
        "await tools.exec({ n: 1 }); import fs from 'node:fs'; await tools.exec({ n: 2 });",
        &limits(),
        &mut Store::new(),
    );
    assert!(
        outcome.error.as_ref().is_some_and(|e| e.message.contains("`import` is not available")),
        "{outcome:?}"
    );
    assert!(host.calls().is_empty(), "script code ran: {:?}", host.calls());
    let (outcome, host) = run_with(
        "tools.exec({ n: 1 }); export const x = 1; import 'never-loaded';",
        &limits(),
        &mut Store::new(),
    );
    assert!(
        outcome.error.as_ref().is_some_and(|e| e.message.contains("`import` is not available")),
        "{outcome:?}"
    );
    assert!(host.calls().is_empty(), "script code ran: {:?}", host.calls());
}

fn has_import_hint(source: &str) -> bool {
    let error = failure(source);
    assert_eq!(error.kind, ErrorKind::Syntax, "{source:?}: {error:?}");
    error.message.contains("`import` is not available")
}

/// The source is not valid as a module (top-level `return`, sloppy-mode syntax, an import in a
/// block), yet the script-mode error sits right after the `import` word.
#[test]
fn imports_get_the_hint_in_scripts_that_are_not_valid_modules() {
    for source in [
        "import fs from \"node:fs\";\nreturn fs.readFileSync(\"a\", \"utf8\");",
        "import fs from 'node:fs'; return 1;",
        "import { readFileSync } from 'node:fs';\nconst t = readFileSync('a');\nreturn t;",
        "import * as fs from 'node:fs'; return fs;",
        "import 'side-effect'; return 1;",
        "text(1);\n  import fs from 'fs';\n  return 2;",
        "const a = 1;\r\nimport fs from 'fs';\r\nreturn a;",
        "import path from 'node:path'; if (a) { return path.join('a', 'b'); }",
        "return 0; import fs from 'fs';",
        "// c\nimport fs from 'fs'; return fs;",
        "text('x'); import fs from \"node:fs/promises\"; return await fs.readFile('a');",
        "import fs from 'fs'; await tools.exec({}); return 1;",
        "with (Math) { text(abs(1)); } import fs from 'fs';",
        "import fs from 'fs'; with (fs) {}",
        "var a = 010; import fs from 'fs';",
        "import fs from 'fs'; delete a;\nvar b = 08;",
        "function f(a, a) {} import fs from 'fs';",
        "arguments = 1; import fs from 'fs';",
        "if (true) { import fs from \"node:fs\"; }",
        "if (a) { import fs from 'node:fs'; }",
    ] {
        assert!(has_import_hint(source), "{source:?}");
    }
}

/// `export` alone and a hashbang line parse as a module but contain no import.
#[test]
fn export_only_and_hashbang_scripts_keep_their_own_error() {
    for source in [
        "export const n = 1;",
        "export {};",
        "export default 1;",
        "export function f() {}",
        "export class A {}",
        "export let x = 1; text(x);",
        "text(1); export const n = 2;",
        "export const a = 1, b = 2;",
        "export { a }; var a = 1;",
        "export async function g() {}",
        "export var v;\nreturn 1;",
        "#!/usr/bin/env node\ntext(42)",
        "#!/usr/bin/env node\nconst x = 1; text(x);",
        "#!node\ntext(1)",
        "#! /bin/sh\nreturn 1",
    ] {
        assert!(!has_import_hint(source), "{source:?}");
    }
}

/// Every import form behind every kind of preceding statement, with a `return` that makes the
/// source invalid as a module. Non-ASCII text before the import shifts QuickJS's byte columns.
#[test]
fn imports_after_other_statements_and_non_ascii_text_get_the_hint() {
    let imports = [
        "import fs from 'node:fs';",
        "import { a } from 'x';",
        "import * as m from 'y';",
        "import 'z';",
        "import d, { e } from 'w';",
        "import fs from \"node:fs/promises\"\n",
        "import {\n  a,\n  b\n} from 'x';\n",
    ];
    let before = [
        "",
        "text(1);",
        "const a = 1;\n",
        "// c\n",
        "/* c */ ",
        "let x = `t`;",
        "function f() {}\n",
        "if (a) { b(); }\n",
        "const re = /x/g;",
        "text('é');",
        "text('😀');",
        "text('日本');",
        "text('𠮷');",
        "const s = 'ünï' + 'çödé';\r\n",
        "/* é */ // 😀\n",
    ];
    for import in imports {
        for prefix in before {
            let source = format!("{prefix}{import} return 1;");
            assert!(has_import_hint(&source), "{source:?}");
        }
    }
}

/// A comment that ends in the word `import` is not an import, and the real error stays.
#[test]
fn a_comment_that_mentions_import_does_not_hide_the_real_error() {
    for source in [
        "const options = {\n  header: true // CSV import\n  delimiter: \",\"\n};",
        "const o = {\n  a: 1 // the import\n  b: 2\n};",
        "const o = {\n  a: 1, // import\n  b: 2 c: 3\n};",
        "text(1) // import\nfoo bar",
        "const x = [1 // import\n 2];",
        "/* import */ const o = { a: 1 // import\n b: 2 };",
        "const o = { a: 1 // import\r\n b: 2 };",
        "const o = { é: 1 // import\n b: 2 };",
        "const o = { a: 1 // import\n \"b\": 2 };",
    ] {
        let error = failure(source);
        assert_eq!(error.kind, ErrorKind::Syntax, "{source:?}");
        assert!(!error.message.contains("not Node"), "{source:?}: {error:?}");
    }
}

const IMPORT_NOTE: &str =
    ". Note: `import` is not available: this script is not Node. Use the host functions: ";

/// The message QuickJS gave, when the note was appended to it (it comes first, the note is the tail).
fn noted_original(source: &str) -> Option<String> {
    let error = failure(source);
    assert_eq!(error.kind, ErrorKind::Syntax, "{source:?}: {error:?}");
    let (original, note) = error.message.split_once(IMPORT_NOTE)?;
    assert!(note.starts_with("tools."), "{source:?}: {error:?}");
    assert!(!original.is_empty() && !original.contains("not Node"), "{source:?}: {error:?}");
    Some(original.to_owned())
}

/// The error without a note: the message is QuickJS's own, whatever it says.
fn plain_message(source: &str) -> String {
    let error = failure(source);
    assert_eq!(error.kind, ErrorKind::Syntax, "{source:?}: {error:?}");
    assert!(!error.message.contains("not Node") && !error.message.contains("Note:"), "{source:?}: {error:?}");
    error.message
}

const LINE_ENDS: [&str; 5] = ["\n", "\r\n", "\r", "\u{2028}", "\u{2029}"];

/// Appending cannot hide anything: the text before the note is the plain QuickJS message of the
/// same error, and a script with the same error but no import gets no note.
#[test]
fn the_import_note_is_appended_to_the_original_message() {
    let hinted = noted_original("import fs from 'node:fs';\nlet = ;").expect("note");
    assert_eq!(hinted, "Unexpected identifier 'fs'");
    for newline in LINE_ENDS {
        let source = format!("const status = true ? \"done\" // CSV import{newline}\"failed\";");
        assert_eq!(noted_original(&source), None, "{source:?}");
        let plain = plain_message(&source);
        assert_eq!(plain, "Unexpected string", "{source:?}");
    }
}

#[test]
fn a_script_with_a_syntax_error_and_no_import_keeps_exactly_the_original_message() {
    for source in ["let = ;", "text(1;", "const o = { a: 1 b: 2 };", "export {};", "important(1) let = ;"] {
        let _ = plain_message(source);
    }
    assert_eq!(plain_message("let = ;"), "unexpected token in expression: ';'");
}

#[test]
fn multi_line_imports_without_a_semicolon_get_the_note() {
    for newline in LINE_ENDS {
        let source =
            ["import {", "  readFile", "} from 'node:fs/promises'", "return readFile('README.md', 'utf8')"]
                .join(newline);
        assert!(noted_original(&source).is_some(), "{source:?}");
    }
}

#[test]
fn an_import_after_a_comment_ending_in_import_and_a_line_end_variant_gets_the_note() {
    for newline in LINE_ENDS {
        let source = format!("// CSV import{newline}import fs from 'node:fs'{newline}return 1");
        assert!(noted_original(&source).is_some(), "{source:?}");
    }
}

#[test]
fn import_text_that_is_not_code_gets_no_note() {
    for source in [
        "// import fs from 'x'\nlet = ;",
        "/* import fs from 'x' */ let = ;",
        "text('import fs from \"x\"'); let = ;",
        "text(\"import fs from 'x'\"); let = ;",
        "text(`import fs from 'x'`); let = ;",
        "text(`a ${1} import fs from 'x'`); let = ;",
        "text(`a ${ {b: 1}.b } import x from 'y'`); let = ;",
        "const s = 'it\\'s import fs'; let = ;",
        "x.import fs = ;",
        "x. /* c */ import fs = ;",
        "reimport fs; let = ;",
        "import_ fs; let = ;",
        "const important = 1; let = ;",
        "export {};\nlet = ;",
        "#!/usr/bin/env node\ntext(42)",
        "export const n = 1;",
    ] {
        assert_eq!(noted_original(source), None, "{source:?}");
    }
}

#[test]
fn import_code_gets_the_note_after_text_that_looks_like_it() {
    for source in [
        "import('x'); let = ;",
        "const m = await import('node:fs'); let = ;",
        "import 'side-effect'; return 1;",
        "import * as fs from 'node:fs'; return 1;",
        "import fs from 'fs'; return 1;",
        "import /* c */ { a } from 'x'; return 1;",
        "text(`${ `a` }`); import fs from 'fs'; return 1;",
        "text(`${ {a: 1}.a }`); import fs from 'fs'; return 1;",
        "const s = '// not a comment'; import fs from 'fs'; return 1;",
        "text('日本語é😀'); import fs from 'fs'; return 1;",
        "/* é */ // 😀\nimport fs from 'fs'; return 1;",
        "return 0; import fs from 'fs';",
        "if (a) { import fs from 'node:fs'; }",
    ] {
        assert!(noted_original(source).is_some(), "{source:?}");
    }
}

/// Documented limit: regex literals are not lexed, so a quote inside one starts a "string" that
/// runs to the line end and an import after it on that line gets no note. The error stays.
#[test]
fn a_quote_in_a_regex_literal_can_hide_the_note_but_never_the_error() {
    let message = plain_message("const pat = /['\"]/; import fs from \"node:fs\";");
    assert_eq!(message, "Unexpected identifier 'fs'");
}

/// With a held directory the file is made in that directory, whatever the name in `spill_dir`
/// refers to by now.
#[test]
fn a_held_spill_directory_is_used_instead_of_its_name() {
    let held = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let fd = rustix::fs::openat(
        rustix::fs::CWD,
        held.path(),
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY,
        rustix::fs::Mode::empty(),
    )
    .unwrap();
    let limits = Limits { spill_dir_fd: Some(Arc::new(fd)), ..output_limits(other.path().to_owned()) };
    let (outcome, _) = run_with("text('abcdefgh')", &limits, &mut Store::new());
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(std::fs::read_dir(held.path()).unwrap().count(), 1);
    assert_eq!(std::fs::read_dir(other.path()).unwrap().count(), 0);
}

/// A script that gave `Object.prototype` a `get` or `set` must not turn the descriptor of a host
/// error's properties into an accessor descriptor: the script still gets the real error.
#[test]
fn inherited_accessor_names_do_not_change_how_a_host_error_arrives() {
    let (outcome, _) = run_with(
        "Object.prototype.get = () => 1;
         Object.prototype.set = () => 1;
         try { await tools.fail({path: 'x'}); } catch (e) { text(e.name + ' ' + e.message + ' ' + e.rule); }",
        &limits(),
        &mut Store::new(),
    );
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(outcome.output, "Violation blocked by policy no-secrets");
}
