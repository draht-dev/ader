//! `read_mb`, `write_mb` and `exec_max` on the real host functions: exact at the limit, typed just
//! above it, charged by what really happened, and never passed by parallel calls.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Barrier;
use std::time::{Duration, Instant};

use ader_config::{Config, SandboxBackend};
use ader_engine::{CallContext, Host, HostError};
use ader_hooks::Redactor;
use ader_tools::ToolHost;
use serde_json::{json, Value};
use tempfile::TempDir;

const MB: usize = 1 << 20;

fn host(dir: &Path, tweak: impl FnOnce(&mut Config)) -> ToolHost {
    let mut config = Config::default();
    config.sandbox.backend = SandboxBackend::Off;
    config.budget.max_file_kb = 4096;
    tweak(&mut config);
    ToolHost::new(dir.to_path_buf(), &config, Redactor::default()).unwrap()
}

fn call(host: &ToolHost, function: &str, args: Value) -> Result<Value, HostError> {
    let cancel = AtomicBool::new(false);
    host.call(function, args, &CallContext::new(Instant::now() + Duration::from_secs(120), &cancel))
}

fn used(host: &ToolHost, rule: &str) -> u64 {
    host.budget_usage().iter().find(|u| u.rule == rule).unwrap().used
}

/// The call was refused by `rule` with these numbers and all the fields of a violation.
fn assert_refused(result: Result<Value, HostError>, rule: &str, limit: u64, used: u64) -> HostError {
    let e = result.unwrap_err();
    assert_eq!(e.name, "Violation", "{e:?}");
    assert_eq!(
        (&e.fields["kind"], &e.fields["rule"], &e.fields["limit"], &e.fields["used"]),
        (&json!("budget"), &json!(rule), &json!(limit), &json!(used)),
        "{e:?}"
    );
    assert!(!e.message.is_empty() && !e.fields["hint"].as_str().unwrap().is_empty(), "{e:?}");
    e
}

fn write(host: &ToolHost, path: &str, bytes: usize) -> Result<Value, HostError> {
    call(host, "fs.write", json!({"path": path, "content": "x".repeat(bytes)}))
}

fn last_audit(dir: &Path) -> Value {
    let log = fs::read_to_string(dir.join(".ader/audit.jsonl")).unwrap();
    serde_json::from_str(log.lines().last().unwrap()).unwrap()
}

#[test]
fn write_mb_holds_exactly_at_its_limit() {
    let dir = TempDir::new().unwrap();
    let h = host(dir.path(), |c| c.budget.write_mb = 2);
    // Overwriting counts again: this is what a script did to fill a disk.
    write(&h, "a", MB).unwrap();
    write(&h, "a", MB).unwrap();
    assert_eq!(used(&h, "budget.write_mb"), 2 * MB as u64);
    let e = assert_refused(write(&h, "b", 1), "budget.write_mb", 2, 3);
    assert!(e.message.contains("0 bytes are left"), "{e:?}");
    assert!(!dir.path().join("b").exists(), "a refused write touches nothing");
    let line = last_audit(dir.path());
    assert_eq!((&line["outcome"], &line["rule"]), (&json!("violation"), &json!("budget.write_mb")));
    write(&h, "empty", 0).expect("a write of nothing fits");
}

#[test]
fn a_loop_of_writes_cannot_leave_more_than_the_budget_behind() {
    let dir = TempDir::new().unwrap();
    let h = host(dir.path(), |c| c.budget.write_mb = 3);
    let done = (0..50).filter(|i| write(&h, &format!("f{i}"), MB / 2).is_ok()).count();
    assert_eq!(done, 6);
    let left: u64 =
        (0..50).filter_map(|i| fs::metadata(dir.path().join(format!("f{i}"))).ok()).map(|m| m.len()).sum();
    assert_eq!(left, 3 * MB as u64);
}

#[test]
fn a_failed_write_uses_no_budget() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("file"), "").unwrap();
    let h = host(dir.path(), |c| {
        c.budget.write_mb = 1;
        c.hooks.deny = vec!["**/denied".parse().unwrap()];
    });
    // Fails in the write itself, by the path rules, and by a deny pattern after the budget step.
    for path in ["file/below", "../outside", "denied"] {
        write(&h, path, MB).expect_err(path);
    }
    assert_eq!(used(&h, "budget.write_mb"), 0);
    write(&h, "a", MB).expect("the whole budget is still there");
}

#[test]
fn read_mb_holds_exactly_at_its_limit() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("mb"), "x".repeat(MB)).unwrap();
    fs::write(dir.path().join("one"), "x").unwrap();
    fs::write(dir.path().join("empty"), "").unwrap();
    let h = host(dir.path(), |c| c.budget.read_mb = 2);
    call(&h, "fs.read", json!({"path": "mb"})).unwrap();
    call(&h, "fs.read", json!({"path": "mb"})).unwrap();
    assert_refused(call(&h, "fs.read", json!({"path": "one"})), "budget.read_mb", 2, 3);
    assert_refused(call(&h, "fs.read", json!({"path": "one", "length": 100})), "budget.read_mb", 2, 3);
    assert_eq!(last_audit(dir.path())["rule"], "budget.read_mb");
    call(&h, "fs.read", json!({"path": "empty"})).expect("reading nothing fits");
}

#[test]
fn a_partial_read_counts_the_part_that_was_read() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("text"), "0123456789é").unwrap();
    // A secret makes `fs.read` look at bytes around the part; they do not count.
    let mut config = Config::default();
    config.sandbox.backend = SandboxBackend::Off;
    let redactor = Redactor::new(["a-secret-that-is-long-enough".to_owned()]);
    let h = ToolHost::new(dir.path().to_path_buf(), &config, redactor).unwrap();
    let mut expected = 0;
    for (args, counted) in [
        (json!({"path": "text", "offset": 2, "length": 4}), 4),
        // The text ends before the two-byte character that the length splits; its byte was read.
        (json!({"path": "text", "offset": 6, "length": 5}), 5),
        (json!({"path": "text", "offset": 11, "length": 4}), 1),
        // More than there is, and past the end.
        (json!({"path": "text", "offset": 8, "length": 100_000}), 4),
        (json!({"path": "text", "offset": 99}), 0),
        (json!({"path": "text"}), 12),
    ] {
        call(&h, "fs.read", args.clone()).unwrap();
        expected += counted;
        assert_eq!(used(&h, "budget.read_mb"), expected, "{args}");
    }
}

#[test]
fn a_failed_read_is_charged_only_what_it_read() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("binary"), [0xFFu8; 100]).unwrap();
    fs::create_dir(dir.path().join("sub")).unwrap();
    let h = host(dir.path(), |c| c.budget.max_file_kb = 1);
    fs::write(dir.path().join("large"), "x".repeat(2000)).unwrap();
    for path in ["missing", "sub", "large", "/etc/hostname"] {
        call(&h, "fs.read", json!({ "path": path })).expect_err(path);
    }
    assert_eq!(used(&h, "budget.read_mb"), 0);
    call(&h, "fs.read", json!({"path": "binary"})).unwrap_err();
    assert_eq!(used(&h, "budget.read_mb"), 100, "it was read before it turned out not to be text");
}

/// A file can hold more than its size says: files in /proc report 0, and a log grows between the
/// check and the read.
#[cfg(target_os = "linux")]
#[test]
fn what_a_file_holds_beyond_its_reported_size_counts_too() {
    let dir = TempDir::new().unwrap();
    std::os::unix::fs::symlink("/proc", dir.path().join("proc")).unwrap();
    fs::write(dir.path().join("almost"), "x".repeat(MB - 10)).unwrap();
    fs::write(dir.path().join("ten"), "0123456789").unwrap();
    let limits = |c: &mut Config| {
        c.budget.read_mb = 1;
        c.allow.read = vec![".".into(), "proc".into()];
    };
    let h = host(dir.path(), limits);
    let text = call(&h, "fs.read", json!({"path": "proc/version"})).unwrap();
    let len = text.as_str().unwrap().len();
    assert!(len > 10);
    assert_eq!(used(&h, "budget.read_mb"), len as u64);

    let h = host(dir.path(), limits);
    call(&h, "fs.read", json!({"path": "almost"})).unwrap();
    assert_refused(call(&h, "fs.read", json!({"path": "proc/version"})), "budget.read_mb", 1, 2);
    assert!(used(&h, "budget.read_mb") <= MB as u64);

    let h = host(dir.path(), limits);
    call(&h, "fs.read", json!({"path": "almost"})).unwrap();
    call(&h, "fs.read", json!({"path": "ten"})).expect("exactly the rest");
}

#[test]
fn parallel_calls_cannot_pass_a_budget_together() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("quarter"), "x".repeat(MB / 4)).unwrap();
    let h = host(dir.path(), |c| {
        c.budget.read_mb = 1;
        c.budget.write_mb = 1;
    });
    let start = Barrier::new(12);
    let succeeded = |run: &(dyn Fn(usize) -> bool + Sync)| {
        std::thread::scope(|scope| {
            let calls: Vec<_> = (0..12)
                .map(|i| {
                    let start = &start;
                    scope.spawn(move || {
                        start.wait();
                        run(i)
                    })
                })
                .collect();
            calls.into_iter().map(|c| c.join().unwrap()).filter(|ok| *ok).count()
        })
    };
    assert_eq!(succeeded(&|_| call(&h, "fs.read", json!({"path": "quarter"})).is_ok()), 4);
    assert_eq!(succeeded(&|i| write(&h, &format!("w{i}"), MB / 4).is_ok()), 4);
    for rule in ["budget.read_mb", "budget.write_mb"] {
        assert_eq!(used(&h, rule), MB as u64, "{rule}");
    }
}

/// A file can hold less than its size says: files in /sys report 4096, and a file can be cut
/// between the check and the read.
#[cfg(target_os = "linux")]
#[test]
fn a_part_that_is_no_longer_there_is_an_error_and_costs_what_was_there() {
    let source = Path::new("/sys/devices/system/cpu/online");
    let Ok(text) = fs::read(source) else {
        eprintln!("SKIPPED: no {}", source.display());
        return;
    };
    let dir = TempDir::new().unwrap();
    std::os::unix::fs::symlink(source.parent().unwrap(), dir.path().join("cpu")).unwrap();
    let h = host(dir.path(), |c| c.allow.read = vec!["cpu".into()]);
    let e = call(&h, "fs.read", json!({"path": "cpu/online", "offset": 0})).unwrap_err();
    assert!(e.name == "Error" && e.message.contains("shorter"), "{e:?}");
    assert_eq!(used(&h, "budget.read_mb"), text.len() as u64);
    // What is there can still be read in parts.
    let part = call(&h, "fs.read", json!({"path": "cpu/online", "length": text.len()})).unwrap();
    assert_eq!(part["text"], String::from_utf8(text).unwrap());
}

#[test]
fn exec_max_counts_programs_that_were_started() {
    let dir = TempDir::new().unwrap();
    // On the search path and executable, but no program: starting it fails.
    let bin = TempDir::new().unwrap();
    fs::write(bin.path().join("broken"), "not a program").unwrap();
    fs::set_permissions(bin.path().join("broken"), fs::Permissions::from_mode(0o755)).unwrap();
    let mut config = Config::default();
    config.sandbox.backend = SandboxBackend::Off;
    config.budget.exec_max = 2;
    config.allow.exec = ["sh", "broken"].map(str::to_owned).to_vec();
    config.hooks.deny = vec!["sh -c denied*".parse().unwrap()];
    let path = format!("{}:{}", bin.path().display(), std::env::var("PATH").unwrap());
    let h = ToolHost::with_search_path(dir.path().to_path_buf(), &config, Redactor::default(), path.as_ref())
        .unwrap();
    let sh = |script: &str| call(&h, "exec", json!({"cmd": "sh", "args": ["-c", script]}));

    call(&h, "exec", json!({"cmd": "broken"})).unwrap_err();
    call(&h, "exec", json!({"cmd": "nowhere"})).unwrap_err();
    sh("denied").unwrap_err();
    assert_eq!(used(&h, "budget.exec_max"), 0);

    // A program that fails was started.
    assert_eq!(sh("exit 3").unwrap()["code"], 3);
    sh("touch second").unwrap();
    assert_refused(sh("touch third"), "budget.exec_max", 2, 3);
    assert!(dir.path().join("second").exists() && !dir.path().join("third").exists());
}

/// Allow rules, then budget, then deny patterns: the first that refuses is the one reported.
#[test]
fn allow_comes_before_budget_and_budget_before_deny() {
    let dir = TempDir::new().unwrap();
    let h = host(dir.path(), |c| {
        c.allow.write = vec!["out".into()];
        c.budget.write_mb = 1;
        c.hooks.deny = vec!["**/secret*".parse().unwrap()];
    });
    let rule = |result: Result<Value, HostError>| result.unwrap_err().fields["rule"].clone();
    assert_eq!(rule(write(&h, "secret", MB + 1)), "allow.write");
    assert_eq!(rule(write(&h, "out/secret", MB + 1)), "budget.write_mb");
    assert_eq!(rule(write(&h, "out/secret", 1)), "hooks.deny");
    assert!(!dir.path().join("out").exists());
}
