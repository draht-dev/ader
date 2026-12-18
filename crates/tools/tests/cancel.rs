//! A cancelled run must not perform the side effect of a call it had already started.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use ader_config::Config;
use ader_engine::{Engine, ErrorKind, Limits, QuickJs, Store};
use ader_hooks::Redactor;
use ader_tools::ToolHost;

fn limits(spill_dir: std::path::PathBuf) -> Limits {
    Limits {
        memory_bytes: 64 << 20,
        time: Duration::from_secs(30),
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

/// A write waits for the project lock; the caller cancels while it waits and the lock is freed
/// right after. The engine's own copy of the flag is only relayed later, so the host has to see
/// the caller's flag itself.
#[test]
fn a_write_queued_behind_the_lock_does_not_land_after_the_caller_cancels() {
    for round in 0..20 {
        let dir = tempfile::tempdir().unwrap();
        let spill = tempfile::tempdir().unwrap();
        let host = Arc::new(
            ToolHost::new(dir.path().to_path_buf(), &Config::default(), Redactor::default()).unwrap(),
        );
        let cancel = AtomicBool::new(false);
        let held = host.project_lock().exclusive();
        let outcome = std::thread::scope(|scope| {
            let run = scope.spawn(|| {
                QuickJs.run(
                    "await tools.fs.write({ path: 'out.txt', content: 'x' });",
                    host.clone(),
                    &limits(spill.path().to_path_buf()),
                    &mut Store::new(),
                    &cancel,
                )
            });
            // The write is the one request queued for the lock.
            let watchdog = std::time::Instant::now() + Duration::from_secs(30);
            while host.project_lock().waiting_writers() == 0 {
                assert!(std::time::Instant::now() < watchdog, "the write never queued");
                std::thread::yield_now();
            }
            cancel.store(true, Ordering::SeqCst);
            drop(held);
            run.join().unwrap()
        });
        assert_eq!(outcome.error.map(|e| e.kind), Some(ErrorKind::Cancelled), "round {round}");
        assert!(!dir.path().join("out.txt").exists(), "round {round}: a cancelled write landed");
    }
}

/// The same with the engine out of the way: the host sees only the caller's flag, the engine's
/// relayed flag (`stop`) is held clear on purpose, and the queued write is still refused.
#[test]
fn a_queued_write_is_refused_on_the_caller_flag_alone() {
    use ader_engine::{CallContext, Host};

    let dir = tempfile::tempdir().unwrap();
    let host =
        Arc::new(ToolHost::new(dir.path().to_path_buf(), &Config::default(), Redactor::default()).unwrap());
    let (cancel, stop) = (AtomicBool::new(false), AtomicBool::new(false));
    let held = host.project_lock().exclusive();
    let result = std::thread::scope(|scope| {
        let call = scope.spawn(|| {
            let mut ctx = CallContext::new(std::time::Instant::now() + Duration::from_secs(60), &cancel);
            ctx.stop = Some(&stop);
            host.call("fs.write", serde_json::json!({"path": "out.txt", "content": "x"}), &ctx)
        });
        let watchdog = std::time::Instant::now() + Duration::from_secs(30);
        while host.project_lock().waiting_writers() == 0 {
            assert!(std::time::Instant::now() < watchdog, "the write never queued");
            std::thread::yield_now();
        }
        cancel.store(true, Ordering::SeqCst);
        drop(held);
        call.join().unwrap()
    });
    let error = result.unwrap_err();
    assert!(error.message.contains("cancelled"), "{error:?}");
    assert!(!stop.load(Ordering::SeqCst), "the engine's flag was set: the caller's was not what refused");
    assert!(!dir.path().join("out.txt").exists());
}
