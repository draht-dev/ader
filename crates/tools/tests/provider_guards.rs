//! What the host guarantees around provider code: no body after a cancel, deadline or stop, and
//! the project lock the provider declared.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ader_config::Config;
use ader_engine::{CallContext, Host, HostError};
use ader_hooks::Redactor;
use ader_tools::CatalogBuilder;
use ader_tools::{ProjectAccess, Source, ToolCatalog, ToolEntry, ToolHost, ToolProvider, TruncateField};
use serde_json::{json, Value};

/// Writes `marker` in its `call`; `budget` can hold the call at a rendezvous.
struct Marker {
    root: PathBuf,
    access: ProjectAccess,
    entered: Mutex<Sender<()>>,
    release: Mutex<Option<Receiver<()>>>,
}

impl ToolProvider for Marker {
    fn project_access(&self, _tool: &ToolEntry) -> ProjectAccess {
        self.access
    }
    fn policy(&self, _tool: &ToolEntry, _args: &Value) -> Result<(), HostError> {
        Ok(())
    }
    fn budget(&self, _tool: &ToolEntry, _args: &Value) -> Result<(), HostError> {
        let release = self.release.lock().unwrap().take();
        if let Some(release) = release {
            self.entered.lock().unwrap().send(()).unwrap();
            release.recv_timeout(Duration::from_secs(10)).unwrap();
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

struct Fixture {
    dir: tempfile::TempDir,
    host: ToolHost,
    entered: Receiver<()>,
    release: Sender<()>,
}

fn fixture(access: ProjectAccess) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let mut builder = CatalogBuilder::with_builtins();
    builder
        .add_tool(ToolEntry::new(&["code"], "touch", Source::Code).input_schema(json!({"type": "object"})));
    let catalog: ToolCatalog = builder.build().unwrap();
    let (entered_tx, entered) = channel();
    let (release, release_rx) = channel();
    let provider = Marker {
        root: dir.path().to_path_buf(),
        access,
        entered: Mutex::new(entered_tx),
        release: Mutex::new(Some(release_rx)),
    };
    let host = ToolHost::new(dir.path().to_path_buf(), &Config::default(), Redactor::default())
        .unwrap()
        .with_catalog(Arc::new(catalog.sanitized(&Redactor::default()).unwrap()))
        .unwrap()
        .with_provider(Source::Code, Arc::new(provider));
    Fixture { dir, host, entered, release }
}

fn marker_exists(f: &Fixture) -> bool {
    f.dir.path().join("marker").exists()
}

/// Runs a provider call that is held in its budget step until `disturb` has run; the error it
/// ends with.
fn held_call(deadline_ms: u64, disturb: impl FnOnce(&AtomicBool, &AtomicBool)) -> (bool, HostError) {
    let f = fixture(ProjectAccess::None);
    let cancel = AtomicBool::new(false);
    let stop = AtomicBool::new(false);
    let ctx = CallContext {
        deadline: Instant::now() + Duration::from_millis(deadline_ms),
        cancel: &cancel,
        stop: Some(&stop),
        seq: None,
    };
    let error = std::thread::scope(|scope| {
        let call = scope.spawn(|| f.host.call("code.touch", json!({}), &ctx));
        f.entered.recv_timeout(Duration::from_secs(10)).unwrap();
        disturb(&cancel, &stop);
        f.release.send(()).unwrap();
        call.join().unwrap().unwrap_err()
    });
    (marker_exists(&f), error)
}

#[test]
fn a_provider_body_does_not_start_after_a_cancel() {
    let (ran, error) = held_call(60_000, |cancel, _| cancel.store(true, Ordering::SeqCst));
    assert!(!ran, "the body ran after the cancel");
    assert!(error.message.contains("was not started"), "{error:?}");
}

#[test]
fn a_provider_body_does_not_start_after_the_deadline() {
    let (ran, error) = held_call(150, |_, _| std::thread::sleep(Duration::from_millis(300)));
    assert!(!ran, "the body ran after the deadline");
    assert!(error.message.contains("was not started"), "{error:?}");
}

#[test]
fn a_provider_body_does_not_start_after_the_engine_stopped_the_call() {
    let (ran, error) = held_call(60_000, |_, stop| stop.store(true, Ordering::SeqCst));
    assert!(!ran, "the body ran after the script ended");
    assert!(error.message.contains("was not started"), "{error:?}");
}

fn short_ctx<'a>(cancel: &'a AtomicBool, ms: u64) -> CallContext<'a> {
    CallContext::new(Instant::now() + Duration::from_millis(ms), cancel)
}

#[test]
fn a_writing_provider_waits_for_a_running_exclusive_call() {
    let f = fixture(ProjectAccess::Write);
    let cancel = AtomicBool::new(false);
    let held = f.host.project_lock().exclusive();
    let error = f.host.call("code.touch", json!({}), &short_ctx(&cancel, 150)).unwrap_err();
    assert!(error.message.contains("waited for other host calls"), "{error:?}");
    assert!(!marker_exists(&f), "the provider wrote while an exclusive call held the project");
    drop(held);
    f.release.send(()).unwrap();
    f.host.call("code.touch", json!({}), &short_ctx(&cancel, 5000)).unwrap();
    assert!(marker_exists(&f));
}

#[test]
fn a_builtin_write_cannot_land_between_a_providers_policy_check_and_its_body() {
    for access in [ProjectAccess::Write, ProjectAccess::Read] {
        let f = fixture(access);
        let cancel = AtomicBool::new(false);
        let long = CallContext::new(Instant::now() + Duration::from_secs(30), &cancel);
        std::thread::scope(|scope| {
            let call = scope.spawn(|| f.host.call("code.touch", json!({}), &long));
            f.entered.recv_timeout(Duration::from_secs(10)).unwrap();
            let write =
                f.host.call("fs.write", json!({"path": "w.txt", "content": "x"}), &short_ctx(&cancel, 200));
            assert!(write.is_err(), "{access:?}: a write ran while the provider's call was in progress");
            assert!(!f.dir.path().join("w.txt").exists());
            f.release.send(()).unwrap();
            call.join().unwrap().unwrap();
        });
        assert!(marker_exists(&f));
    }
}

#[test]
fn a_reading_provider_shares_the_project_with_readers_and_a_metadata_provider_never_waits() {
    let reading = fixture(ProjectAccess::Read);
    let cancel = AtomicBool::new(false);
    let _reader = reading.host.project_lock().shared();
    reading.release.send(()).unwrap();
    reading.host.call("code.touch", json!({}), &short_ctx(&cancel, 5000)).unwrap();

    let none = fixture(ProjectAccess::None);
    let _held = none.host.project_lock().exclusive();
    none.release.send(()).unwrap();
    none.host.call("code.touch", json!({}), &short_ctx(&cancel, 5000)).unwrap();
}
