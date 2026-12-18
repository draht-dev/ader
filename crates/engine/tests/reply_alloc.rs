//! A host reply far over the cap must not be copied whole on its way to the refusal. Measured
//! as the process's peak resident memory, since the workspace forbids the `unsafe` a counting
//! allocator needs.
#![cfg(target_os = "linux")]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use ader_engine::{CallContext, Engine, Host, HostError, Limits, QuickJs, Store};
use serde_json::Value;

const PAYLOAD: usize = 48 << 20;

/// The process's peak resident set so far, in bytes.
fn peak_rss() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").expect("proc status");
    let line = status.lines().find(|l| l.starts_with("VmHWM:")).expect("VmHWM line");
    let kib: u64 = line.split_whitespace().nth(1).and_then(|n| n.parse().ok()).expect("VmHWM value");
    kib * 1024
}

struct Big {
    peak_with_value: AtomicU64,
}

impl Host for Big {
    fn functions(&self) -> Vec<String> {
        vec!["big".into()]
    }

    fn call(&self, _function: &str, _args: Value, _ctx: &CallContext<'_>) -> Result<Value, HostError> {
        let value = Value::String("a".repeat(PAYLOAD));
        // The peak so far includes the host's own value; anything the engine adds on top of it
        // raises this mark.
        self.peak_with_value.store(peak_rss(), Ordering::SeqCst);
        Ok(value)
    }
}

#[test]
fn an_oversized_reply_is_not_copied_whole_on_its_way_to_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let limits = Limits {
        memory_bytes: 64 << 20,
        time: Duration::from_secs(20),
        output_bytes: 64 << 10,
        spill_dir: dir.path().to_path_buf(),
        spill_dir_fd: None,
        spill_bytes: 0,
        spill_mask: None,
        concurrent_calls: 1,
        max_reply_bytes: 1024,
        max_pending_reply_bytes: 64 << 20,
    };
    let host = Arc::new(Big { peak_with_value: AtomicU64::new(0) });
    let outcome = QuickJs.run(
        "try { await tools.big({}); return 'no error'; } catch (e) { return String(e.message).slice(0, 40); }",
        host.clone(),
        &limits,
        &mut Store::new(),
        &AtomicBool::new(false),
    );
    assert!(outcome.ok, "{outcome:?}");
    assert!(outcome.output.contains("the reply of"), "{}", outcome.output);
    let extra = peak_rss().saturating_sub(host.peak_with_value.load(Ordering::SeqCst));
    // A copy of the value would add all of PAYLOAD.
    assert!(extra < 16 << 20, "the reply path raised the peak by {extra} bytes over a {PAYLOAD}-byte value");
}
