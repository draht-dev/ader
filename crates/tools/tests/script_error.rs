//! A script that ends in an error must stop the calls it left running before any of them can
//! start its side effect, however long the engine still takes to report the calls it refused.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ader_config::Config;
use ader_engine::{CallContext, Engine, ErrorKind, Host, HostError, Limits, QuickJs, Store};
use ader_hooks::Redactor;
use ader_tools::{
    CatalogBuilder, ProjectAccess, Source, ToolCatalog, ToolEntry, ToolHost, ToolProvider, TruncateField,
};
use serde_json::{json, Value};

/// A Write provider that stays in `budget` until released and then writes `marker`.
struct Holding {
    root: PathBuf,
    entered: Mutex<Sender<()>>,
    release: Mutex<Option<Receiver<()>>>,
}

impl ToolProvider for Holding {
    fn project_access(&self, _tool: &ToolEntry) -> ProjectAccess {
        ProjectAccess::Write
    }
    fn policy(&self, _tool: &ToolEntry, _args: &Value) -> Result<(), HostError> {
        Ok(())
    }
    fn budget(&self, _tool: &ToolEntry, _args: &Value) -> Result<(), HostError> {
        let release = self.release.lock().unwrap().take();
        if let Some(release) = release {
            self.entered.lock().unwrap().send(()).unwrap();
            release.recv_timeout(Duration::from_secs(30)).unwrap();
        }
        Ok(())
    }
    fn truncate(&self, _tool: &ToolEntry) -> &'static [TruncateField<'static>] {
        &[]
    }
    fn call(&self, _tool: &ToolEntry, _args: &Value, _ctx: &CallContext<'_>) -> Result<Value, HostError> {
        fs::write(self.root.join("marker"), "ran").unwrap();
        Ok(json!("done"))
    }
}

/// The real host, except for two things, which together make the order of events a rendezvous
/// and not a matter of timing.
///
/// The report of one refused call (`gate.done`) does not return until the held call has returned
/// (at most 3 s): the engine's own message loop is stuck in that report, so a stop flag that waits
/// for the loop comes too late, and one the script thread sets itself is already there.
///
/// A held call (`held`) is let go by a watcher the moment the engine's stop flag is observably
/// set. If the flag is still not set 1 s into the report, the script thread has long ended
/// without setting it: the call is let go anyway, and its body runs and writes. A correct engine
/// never gets there; an engine that sets the flag late always does.
struct SlowReport {
    inner: Arc<ToolHost>,
    held: &'static str,
    release: Mutex<Option<Sender<()>>>,
    report_began: Mutex<Option<Instant>>,
    held_returned: AtomicBool,
    /// The held call has got as far as the test needs (set by the test, or on entry to the call
    /// when `marks_entry`); the script waits for it through `gate.entered` before it goes on.
    entered: AtomicBool,
    marks_entry: bool,
}

impl SlowReport {
    fn new(inner: Arc<ToolHost>, held: &'static str, release: Sender<()>, marks_entry: bool) -> Self {
        Self {
            entered: AtomicBool::new(false),
            marks_entry,
            inner,
            held,
            release: Mutex::new(Some(release)),
            report_began: Mutex::new(None),
            held_returned: AtomicBool::new(false),
        }
    }

    fn watch(&self, ctx: &CallContext<'_>) {
        let stopped = || ctx.stop.is_some_and(|flag| flag.load(Ordering::SeqCst));
        let flag_is_late = || {
            self.report_began.lock().unwrap().is_some_and(|began| began.elapsed() > Duration::from_secs(1))
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        while !stopped() && !flag_is_late() && !self.held_returned.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "the script never ended");
            std::thread::sleep(Duration::from_millis(1));
        }
        if let Some(release) = self.release.lock().unwrap().take() {
            let _ = release.send(());
        }
    }
}

impl Host for SlowReport {
    fn functions(&self) -> Vec<String> {
        let mut names = self.inner.functions();
        names.push("gate.done".into());
        names.push("gate.entered".into());
        names
    }
    fn call(&self, function: &str, args: Value, ctx: &CallContext<'_>) -> Result<Value, HostError> {
        if function == "gate.entered" {
            let limit = Instant::now() + Duration::from_secs(30);
            while !self.entered.load(Ordering::SeqCst) {
                assert!(Instant::now() < limit, "the held call never got in");
                std::thread::sleep(Duration::from_millis(1));
            }
            return Ok(Value::Null);
        }
        if function != self.held {
            return self.inner.call(function, args, ctx);
        }
        if self.marks_entry {
            self.entered.store(true, Ordering::SeqCst);
        }
        std::thread::scope(|scope| {
            scope.spawn(|| self.watch(ctx));
            let result = self.inner.call(function, args, ctx);
            self.held_returned.store(true, Ordering::SeqCst);
            result
        })
    }
    fn call_number(&self) -> Option<u64> {
        self.inner.call_number()
    }
    fn call_refused(&self, function: &str, seq: Option<u64>, reason: &str, ctx: &CallContext<'_>) {
        if function != "gate.done" {
            return self.inner.call_refused(function, seq, reason, ctx);
        }
        let began = Instant::now();
        *self.report_began.lock().unwrap() = Some(began);
        while !self.held_returned.load(Ordering::SeqCst) && began.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

fn limits(spill_dir: PathBuf) -> Limits {
    Limits {
        memory_bytes: 64 << 20,
        time: Duration::from_secs(60),
        output_bytes: 4096,
        spill_dir,
        spill_dir_fd: None,
        spill_bytes: 0,
        spill_mask: None,
        concurrent_calls: 4,
        max_reply_bytes: 1 << 20,
        max_pending_reply_bytes: 1 << 20,
    }
}

/// The script starts `first`, queues 18,000 reads (all but the first thousand are refused), reports
/// a refusal that takes long, and throws.
fn script(first: &str) -> String {
    format!(
        "{first}
         await tools.gate.entered({{}});
         for (let i = 0; i < 18000; i++) {{ try {{ tools.fs.read({{ path: 'absent' }}); }} catch (e) {{}} }}
         try {{ tools.gate.done({{}}); }} catch (e) {{}}
         throw new Error('boom');"
    )
}

fn run(host: Arc<SlowReport>, code: &str) {
    let spill = tempfile::tempdir().unwrap();
    let outcome = QuickJs.run(
        code,
        host,
        &limits(spill.path().to_path_buf()),
        &mut Store::new(),
        &AtomicBool::new(false),
    );
    assert_eq!(outcome.error.map(|e| e.kind), Some(ErrorKind::Thrown));
}

#[test]
fn a_provider_held_in_its_budget_does_not_write_after_the_script_threw() {
    let dir = tempfile::tempdir().unwrap();
    let mut builder = CatalogBuilder::with_builtins();
    builder
        .add_tool(ToolEntry::new(&["code"], "touch", Source::Code).input_schema(json!({"type": "object"})));
    let catalog: ToolCatalog = builder.build().unwrap();
    let (entered_tx, entered) = channel();
    let (release, release_rx) = channel();
    let provider = Holding {
        root: dir.path().to_path_buf(),
        entered: Mutex::new(entered_tx),
        release: Mutex::new(Some(release_rx)),
    };
    let inner = ToolHost::new(dir.path().to_path_buf(), &Config::default(), Redactor::default())
        .unwrap()
        .with_catalog(Arc::new(catalog.sanitized(&Redactor::default()).unwrap()))
        .unwrap()
        .with_provider(Source::Code, Arc::new(provider));
    let host = Arc::new(SlowReport::new(Arc::new(inner), "code.touch", release, false));
    // The held call must be in `budget` before the script goes on: the script waits for this.
    let seen = host.clone();
    let waiter = std::thread::spawn(move || {
        entered.recv_timeout(Duration::from_secs(30)).unwrap();
        seen.entered.store(true, Ordering::SeqCst);
    });
    run(host, &script("tools.code.touch({});"));
    waiter.join().unwrap();
    assert!(!dir.path().join("marker").exists(), "the provider wrote after the script had ended");
}

#[test]
fn an_fs_write_waiting_for_the_project_does_not_land_after_the_script_threw() {
    let dir = tempfile::tempdir().unwrap();
    let inner =
        Arc::new(ToolHost::new(dir.path().to_path_buf(), &Config::default(), Redactor::default()).unwrap());
    let (release, release_rx) = channel::<()>();
    let (held, held_rx) = channel::<()>();
    let host = Arc::new(SlowReport::new(inner.clone(), "fs.write", release, true));
    std::thread::scope(|scope| {
        let project = &*inner;
        scope.spawn(move || {
            let guard = project.project_lock().exclusive();
            held.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(30)).unwrap();
            drop(guard);
        });
        held_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        run(host, &script("tools.fs.write({ path: 'out.txt', content: 'x' });"));
    });
    assert!(!dir.path().join("out.txt").exists(), "fs.write landed after the script had ended");
}
