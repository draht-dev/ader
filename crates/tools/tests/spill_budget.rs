//! Output cut after text conversion is charged to the task's spill budget like any other spill.

use std::fs;
use std::sync::atomic::AtomicBool;
use std::sync::Barrier;
use std::time::{Duration, Instant};

use ader_config::Config;
use ader_engine::{CallContext, Host};
use ader_hooks::Redactor;
use ader_tools::ToolHost;
use serde_json::json;

/// Runs `calls` parallel `exec cat data` on a file of invalid UTF-8, which the conversion to
/// text makes three times longer than the bytes read, and returns the sizes of the spill files.
fn parallel_cat(bytes: usize, budget: u64, calls: usize) -> Vec<u64> {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("data"), vec![0xff; bytes]).unwrap();
    let mut config = Config::default();
    config.allow.exec = vec!["cat".into()];
    config.hooks.truncate_kb = 1;
    let host =
        ToolHost::new(dir.path().to_owned(), &config, Redactor::default()).unwrap().with_spill_budget(budget);
    let cancel = AtomicBool::new(false);
    let gate = Barrier::new(calls);
    std::thread::scope(|scope| {
        let jobs: Vec<_> = (0..calls)
            .map(|_| {
                scope.spawn(|| {
                    gate.wait();
                    let ctx =
                        CallContext { deadline: Instant::now() + Duration::from_secs(30), cancel: &cancel };
                    host.call("exec", json!({"cmd": "cat", "args": ["data"]}), &ctx).unwrap()
                })
            })
            .collect();
        for job in jobs {
            let result = job.join().unwrap();
            // Cut either way; the file is only there when the budget had room.
            assert_eq!(result["truncated"], true, "{result}");
        }
    });
    let spills = host.spills().path().map(|dir| fs::read_dir(dir).unwrap().collect::<Vec<_>>());
    spills.unwrap_or_default().into_iter().map(|e| e.unwrap().metadata().unwrap().len()).collect()
}

#[test]
fn a_zero_budget_writes_no_spill_file_for_converted_text() {
    assert_eq!(parallel_cat(800, 0, 1), Vec::<u64>::new());
    assert_eq!(parallel_cat(800, 0, 4), Vec::<u64>::new());
}

#[test]
fn converted_text_shares_the_budget_across_parallel_calls() {
    // Each converted text is 2400 bytes: room for two of the four calls.
    let sizes = parallel_cat(800, 5000, 4);
    assert!(sizes.iter().sum::<u64>() <= 5000, "{sizes:?}");
    assert_eq!(sizes.len(), 2, "{sizes:?}");
}
