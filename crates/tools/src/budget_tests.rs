//! What a running call holds of a budget, seen from a call next to it. Reads are the calls that
//! can overlap: writes and programs hold the host's lock alone.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

use ader_config::Config;
use ader_engine::{CallContext, Host};
use ader_hooks::Redactor;
use serde_json::json;

use crate::ToolHost;

/// One read is paused after its budget step, before it read a byte. A second one that fits only
/// without the first must be refused at that moment, not when the first is charged.
#[test]
fn a_read_that_has_not_finished_counts_against_the_next_one() {
    const WAIT: Duration = Duration::from_secs(10);
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("most"), "x".repeat(700 * 1024)).unwrap();
    let mut config = Config::default();
    config.budget.read_mb = 1;
    let host = ToolHost::new(dir.path().to_path_buf(), &config, Redactor::default()).unwrap();
    let (paused, at_pause) = mpsc::channel();
    let (resume, resumed) = mpsc::channel::<()>();
    let (paused, resumed, first) = (Mutex::new(paused), Mutex::new(resumed), AtomicBool::new(true));
    *host.after_budget.lock().unwrap() = Some(Box::new(move || {
        if first.swap(false, Ordering::SeqCst) {
            paused.lock().unwrap().send(()).unwrap();
            resumed.lock().unwrap().recv_timeout(3 * WAIT).unwrap();
        }
    }));
    let cancel = AtomicBool::new(false);
    let ctx = CallContext::new(Instant::now() + 6 * WAIT, &cancel);
    let read = || host.call("fs.read", json!({"path": "most"}), &ctx);

    std::thread::scope(|scope| {
        let running = scope.spawn(read);
        at_pause.recv_timeout(WAIT).unwrap();
        let (answer, answered) = mpsc::channel();
        scope.spawn(move || answer.send(read()));
        let next = answered.recv_timeout(WAIT);
        resume.send(()).unwrap();
        assert!(running.join().unwrap().is_ok());
        let refused = next.expect("the second read was not refused while the first ran").unwrap_err();
        assert_eq!(
            (&refused.fields["rule"], &refused.fields["used"]),
            (&json!("budget.read_mb"), &json!(2)),
            "{refused:?}"
        );
    });
}
