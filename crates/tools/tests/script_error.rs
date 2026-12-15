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

/// The real host, except for two things.
///
/// The report of one refused call (`gate.done`) takes 400 ms: the script thread has long ended
/// while the engine is still busy reporting, which is where a stop flag set by the engine's own
/// message loop comes too late.
///
/// A held call (`held`) is let go by a watcher as soon as the engine's stop flag is observably
/// set, or, if it never is, 100 ms after that report began. A correct engine therefore always has
/// the stop flag set before the held call can look at it, so the body must not run; an engine that
/// sets the flag late lets the call go first and the body runs.
struct SlowReport {
    inner: Arc<ToolHost>,
    held: &'static str,
    release: Mutex<Option<Sender<()>>>,
    report_began: Mutex<Option<Instant>>,
}

impl SlowReport {
    fn new(inner: Arc<ToolHost>, held: &'static str, release: Sender<()>) -> Self {
        Self { inner, held, release: Mutex::new(Some(release)), report_began: Mutex::new(None) }
    }

    fn watch(&self, ctx: &CallContext<'_>) {
        let stopped = || ctx.stop.is_some_and(|flag| flag.load(Ordering::SeqCst));
        let overdue = || {
            self.report_began
                .lock()
                .unwrap()
                .is_some_and(|began| began.elapsed() > Duration::from_millis(100))
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        while !stopped() && !overdue() && Instant::now() < deadline {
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
        names
    }
    fn call(&self, function: &str, args: Value, ctx: &CallContext<'_>) -> Result<Value, HostError> {
        if function != self.held {
            return self.inner.call(function, args, ctx);
        }
        std::thread::scope(|scope| {
            scope.spawn(|| self.watch(ctx));
            self.inner.call(function, args, ctx)
        })
    }
    fn call_number(&self) -> Option<u64> {
        self.inner.call_number()
    }
    fn call_refused(&self, function: &str, seq: Option<u64>, reason: &str) {
        if function != "gate.done" {
            return self.inner.call_refused(function, seq, reason);
        }
        *self.report_began.lock().unwrap() = Some(Instant::now());
        std::thread::sleep(Duration::from_millis(400));
    }
}

fn limits(spill_dir: PathBuf) -> Limits {
    Limits {
        memory_bytes: 64 << 20,
        time: Duration::from_secs(60),
        output_bytes: 4096,
        spill_dir,
        spill_bytes: 0,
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
    let host = Arc::new(SlowReport::new(Arc::new(inner), "code.touch", release));
    // The held call must be in `budget` before the script goes on.
    let waiter = std::thread::spawn(move || entered.recv_timeout(Duration::from_secs(30)).unwrap());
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
    let host = Arc::new(SlowReport::new(inner.clone(), "fs.write", release));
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
