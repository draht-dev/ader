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
    // These tests are about spill accounting, not the sandbox: run the program directly.
    config.sandbox.backend = ader_config::SandboxBackend::Off;
    let host =
        ToolHost::new(dir.path().to_owned(), &config, Redactor::default()).unwrap().with_spill_budget(budget);
    let cancel = AtomicBool::new(false);
    let gate = Barrier::new(calls);
    std::thread::scope(|scope| {
        let jobs: Vec<_> = (0..calls)
            .map(|_| {
                scope.spawn(|| {
                    gate.wait();
                    let ctx = CallContext::new(Instant::now() + Duration::from_secs(30), &cancel);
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

/// Runs `sh -c script` in a project whose spill budget is 4096 bytes and truncation 1 KiB;
/// the script runs while the first `exec` is streaming.
fn exec_sh(host: &ToolHost, script: &str) -> serde_json::Value {
    let cancel = AtomicBool::new(false);
    let ctx = CallContext::new(Instant::now() + Duration::from_secs(30), &cancel);
    host.call("exec", json!({"cmd": "sh", "args": ["-c", script]}), &ctx).unwrap()
}

fn sh_host(dir: &std::path::Path) -> ToolHost {
    let mut config = Config::default();
    config.allow.exec = vec!["sh".into()];
    config.hooks.truncate_kb = 1;
    // These tests are about spill accounting, not the sandbox: run the program directly.
    config.sandbox.backend = ader_config::SandboxBackend::Off;
    ToolHost::new(dir.to_owned(), &config, Redactor::default()).unwrap().with_spill_budget(4096)
}

/// 2048 bytes make a spill, `tamper` runs while it is open, then output that exhausts the budget
/// makes the stream delete it.
fn tampered_script(tamper: &str) -> String {
    format!(
        "head -c 2048 /dev/zero | tr '\\000' x; \
         i=0; until f=$(ls .ader/tmp/*/out-* 2>/dev/null); [ -n \"$f\" ]; do sleep 0.05; i=$((i+1)); [ $i -lt 200 ] || exit 3; done; \
         {tamper} || exit 4; \
         head -c 8192 /dev/zero | tr '\\000' x"
    )
}

fn bytes_on_disk(host: &ToolHost) -> u64 {
    let dir = host.spills().path().unwrap().parent().unwrap().to_owned();
    fn sum(dir: &std::path::Path) -> u64 {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap())
            .map(
                |e| {
                    if e.file_type().unwrap().is_dir() {
                        sum(&e.path())
                    } else {
                        e.metadata().unwrap().len()
                    }
                },
            )
            .sum()
    }
    sum(&dir)
}

#[test]
fn a_hard_linked_spill_is_not_refunded_when_the_stream_deletes_it() {
    let dir = tempfile::tempdir().unwrap();
    let host = sh_host(dir.path());
    let first = exec_sh(&host, &tampered_script("ln \"$f\" \"$f.link\""));
    // The tampering happened: the script did not give up waiting for the spill or fail to link.
    assert!(first["code"] != 3 && first["code"] != 4, "the tampering did not happen: {first}");
    assert!(
        fs::read_dir(host.spills().path().unwrap()).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".link")),
        "no hard link was made"
    );
    // The link keeps 2048 bytes: a second 4096-byte spill must not fit.
    let second = exec_sh(&host, "head -c 4096 /dev/zero | tr '\\000' x");
    assert_eq!(second["truncated"], true, "{second}");
    assert!(bytes_on_disk(&host) <= 4096, "{} bytes on disk", bytes_on_disk(&host));
}

#[test]
fn a_renamed_and_replaced_spill_keeps_its_bytes_charged_and_the_replacement_alive() {
    let dir = tempfile::tempdir().unwrap();
    let host = sh_host(dir.path());
    let first = exec_sh(&host, &tampered_script("mv \"$f\" \"$f.kept\" && echo foreign > \"$f\""));
    assert!(first["code"] != 3 && first["code"] != 4, "the tampering did not happen: {first}");
    let spill_dir = host.spills().path().unwrap().to_owned();
    let names: Vec<_> = fs::read_dir(&spill_dir).unwrap().map(|e| e.unwrap().path()).collect();
    let replacement = names.iter().find(|p| p.extension().is_none_or(|e| e != "kept")).unwrap();
    assert_eq!(fs::read_to_string(replacement).unwrap(), "foreign\n", "{names:?}");
    let second = exec_sh(&host, "head -c 4096 /dev/zero | tr '\\000' x");
    assert_eq!(second["truncated"], true, "{second}");
    assert!(bytes_on_disk(&host) <= 4096 + 8, "{} bytes on disk", bytes_on_disk(&host));
}
