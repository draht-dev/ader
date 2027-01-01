use std::fs;
use std::os::unix::fs::{symlink, MetadataExt};
use std::path::Path;
use std::time::Duration;

use ader_config::{Config, SandboxBackend};
use ader_engine::{CallContext, Host, HostError};
use ader_hooks::{env_secrets, Redactor};
use ader_tools::ToolHost;
use serde_json::{json, Value};
use tempfile::TempDir;

/// `Host::call` with a generous deadline and no cancellation.
trait Invoke {
    fn invoke(&self, function: &str, args: Value) -> Result<Value, HostError>;
}

impl<T: Host> Invoke for T {
    fn invoke(&self, function: &str, args: Value) -> Result<Value, HostError> {
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let ctx = CallContext::new(std::time::Instant::now() + Duration::from_secs(600), &cancel);
        self.call(function, args, &ctx)
    }
}

/// These tests are about `exec`'s behaviour, not the OS sandbox (its tests are in `ader`'s `tests/sandbox.rs`,
/// where the helper binary exists).
fn off() -> Config {
    let mut config = Config::default();
    config.sandbox.backend = SandboxBackend::Off;
    config
}

fn host_with(dir: &Path, tweak: impl FnOnce(&mut Config)) -> ToolHost {
    let mut config = off();
    tweak(&mut config);
    ToolHost::new(dir.to_path_buf(), &config, Redactor::new(env_secrets())).unwrap()
}

fn host(dir: &Path) -> ToolHost {
    host_with(dir, |_| {})
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

fn expect_violation(result: Result<Value, HostError>, rule: &str, kind: &str) -> HostError {
    let err = result.unwrap_err();
    assert_eq!(err.name, "Violation", "{err:?}");
    assert_eq!(err.fields["rule"], rule, "{err:?}");
    assert_eq!(err.fields["kind"], kind, "{err:?}");
    assert!(err.fields["hint"].as_str().is_some_and(|h| !h.is_empty()));
    err
}

fn audit_lines(dir: &Path) -> Vec<Value> {
    fs::read_to_string(dir.join(".ader/audit.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).expect("every audit line is JSON"))
        .collect()
}

// Policy

#[test]
fn write_outside_allow_write_is_a_typed_violation() {
    let dir = TempDir::new().unwrap();
    let h = host_with(dir.path(), |c| c.allow.write = strings(&["out"]));
    let err = expect_violation(
        h.invoke("fs.write", json!({"path": "src/x.txt", "content": "x"})),
        "allow.write",
        "policy",
    );
    assert!(err.fields["hint"].as_str().unwrap().contains("`out`"));
    assert!(!dir.path().join("src").exists());
    h.invoke("fs.write", json!({"path": "out/deep/x.txt", "content": "ok"})).unwrap();
    assert_eq!(fs::read_to_string(dir.path().join("out/deep/x.txt")).unwrap(), "ok");
}

#[test]
fn dotdot_absolute_and_symlink_escapes_are_blocked() {
    let dir = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    fs::create_dir(dir.path().join("out")).unwrap();
    symlink(outside.path(), dir.path().join("out/link")).unwrap();
    symlink(outside.path().join("missing"), dir.path().join("out/dangling")).unwrap();
    let h = host_with(dir.path(), |c| {
        c.allow.write = strings(&["out"]);
        c.allow.read = strings(&["out"]);
    });
    let abs_inside = dir.path().join("src/x").to_string_lossy().into_owned();
    let abs_outside = outside.path().join("x").to_string_lossy().into_owned();
    for path in
        ["out/../src/x", "../escape", abs_inside.as_str(), abs_outside.as_str(), "out/link/x", "out/link"]
    {
        expect_violation(
            h.invoke("fs.write", json!({"path": path, "content": "x"})),
            "allow.write",
            "policy",
        );
    }
    assert!(h.invoke("fs.write", json!({"path": "out/dangling", "content": "x"})).is_err());
    assert!(!outside.path().join("x").exists() && !outside.path().join("missing").exists());

    fs::write(outside.path().join("secret.txt"), "s").unwrap();
    expect_violation(h.invoke("fs.read", json!({"path": "out/link/secret.txt"})), "allow.read", "policy");
    expect_violation(h.invoke("fs.list", json!({"path": "out/link"})), "allow.read", "policy");
    // An absolute path inside the root is accepted.
    let inside = dir.path().join("out/a.txt").to_string_lossy().into_owned();
    h.invoke("fs.write", json!({"path": inside, "content": "a"})).unwrap();
    assert_eq!(h.invoke("fs.read", json!({"path": "out/a.txt"})).unwrap(), json!("a"));
}

#[test]
fn protected_paths_cannot_be_changed() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join(".git/hooks")).unwrap();
    fs::create_dir_all(dir.path().join(".ader")).unwrap();
    fs::write(dir.path().join("ader.toml"), "").unwrap();
    fs::write(dir.path().join("a.txt"), "a").unwrap();
    symlink(dir.path().join(".git"), dir.path().join("g")).unwrap();
    let h = host(dir.path());
    for path in [".git/hooks/pre-commit", ".git/config", ".ader/audit.jsonl", "ader.toml", "g/hooks/x", "."] {
        expect_violation(h.invoke("fs.write", json!({"path": path, "content": "x"})), "protected", "policy");
    }
    expect_violation(h.invoke("fs.remove", json!({"path": "ader.toml"})), "protected", "policy");
    expect_violation(h.invoke("fs.remove", json!({"path": ".git/hooks"})), "protected", "policy");
    expect_violation(
        h.invoke("fs.rename", json!({"from": "ader.toml", "to": "b.toml"})),
        "protected",
        "policy",
    );
    expect_violation(
        h.invoke("fs.rename", json!({"from": "a.txt", "to": ".git/hooks/pre-commit"})),
        "protected",
        "policy",
    );
    assert!(dir.path().join("ader.toml").exists());
    assert!(!dir.path().join(".git/hooks/pre-commit").exists());
    // Reading them stays allowed.
    h.invoke("fs.read", json!({"path": "ader.toml"})).unwrap();
}

#[test]
fn remove_and_rename_act_on_the_link_not_its_target() {
    let dir = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    fs::write(outside.path().join("keep"), "k").unwrap();
    symlink(outside.path().join("keep"), dir.path().join("l")).unwrap();
    let h = host(dir.path());
    h.invoke("fs.remove", json!({"path": "l"})).unwrap();
    assert!(outside.path().join("keep").exists());
    assert!(dir.path().join("l").symlink_metadata().is_err());
}

#[test]
fn fs_remove_and_rename() {
    let dir = TempDir::new().unwrap();
    let h = host(dir.path());
    h.invoke("fs.write", json!({"path": "d/f.txt", "content": "x"})).unwrap();
    let err = h.invoke("fs.remove", json!({"path": "d"})).unwrap_err();
    assert!(err.message.contains("empty"), "{}", err.message);
    assert_eq!(
        h.invoke("fs.rename", json!({"from": "d/f.txt", "to": "e/g.txt"})).unwrap(),
        json!({"renamed": true})
    );
    assert_eq!(h.invoke("fs.remove", json!({"path": "e/g.txt"})).unwrap(), json!({"removed": true}));
    assert_eq!(h.invoke("fs.remove", json!({"path": "d"})).unwrap(), json!({"removed": true}));
    assert!(h.invoke("fs.remove", json!({"path": "nope"})).is_err());
}

#[test]
fn argument_errors_name_the_argument_and_the_shape() {
    let dir = TempDir::new().unwrap();
    let h = host(dir.path());
    let e = h.invoke("fs.write", json!({"path": "a"})).unwrap_err();
    assert!(
        e.message.contains("missing argument `content`")
            && e.message.contains("{ path: string, content: string }")
    );
    let e = h.invoke("fs.read", json!({"path": "a", "len": 3})).unwrap_err();
    assert!(
        e.message.contains("unknown argument `len`") && e.message.contains("offset?: number"),
        "{}",
        e.message
    );
    let e = h.invoke("fs.read", json!({"path": 3})).unwrap_err();
    assert!(e.message.contains("`path` must be a string"));
    assert!(h.invoke("net.fetch", json!({})).unwrap_err().message.contains("unknown host function"));
}

// Budgets and reads

#[test]
fn reading_a_file_over_the_limit_fails_with_a_usable_hint() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("big.txt"), "x".repeat(3000)).unwrap();
    let h = host_with(dir.path(), |c| c.budget.max_file_kb = 1);
    let err =
        expect_violation(h.invoke("fs.read", json!({"path": "big.txt"})), "budget.max_file_kb", "budget");
    assert_eq!((err.fields["limit"].as_u64(), err.fields["used"].as_u64()), (Some(1), Some(3)));
    let hint = err.fields["hint"].as_str().unwrap();
    assert!(
        hint.contains("tools.fs.read({ path, offset, length })") && hint.contains("length <= 1024 bytes"),
        "{hint}"
    );
    expect_violation(
        h.invoke("fs.read", json!({"path": "big.txt", "length": 2048})),
        "budget.max_file_kb",
        "budget",
    );

    // Following the hint works.
    let mut text = String::new();
    let mut offset = 0;
    loop {
        let part = h.invoke("fs.read", json!({"path": "big.txt", "offset": offset, "length": 1024})).unwrap();
        text += part["text"].as_str().unwrap();
        offset = part["offset"].as_u64().unwrap() + part["bytes"].as_u64().unwrap();
        assert_eq!(part["total_bytes"], 3000);
        if part["eof"] == true {
            break;
        }
    }
    assert_eq!(text.len(), 3000);
}

#[test]
fn write_over_the_limit_is_a_budget_violation() {
    let dir = TempDir::new().unwrap();
    let h = host_with(dir.path(), |c| c.budget.max_file_kb = 1);
    let e = expect_violation(
        h.invoke("fs.write", json!({"path": "a", "content": "x".repeat(1025)})),
        "budget.max_file_kb",
        "budget",
    );
    assert_eq!(e.fields["limit"], 1);
    assert!(!dir.path().join("a").exists());
    assert_eq!(
        h.invoke("fs.write", json!({"path": "a", "content": "x".repeat(1024)})).unwrap(),
        json!({"bytes": 1024})
    );
}

#[test]
fn three_megabyte_multibyte_file_reads_back_exactly_in_parts() {
    let dir = TempDir::new().unwrap();
    let original = "aé€😀 ".repeat(3_000_000 / 11 + 1);
    assert!(original.len() >= 3_000_000);
    fs::write(dir.path().join("m.txt"), &original).unwrap();
    let h = host(dir.path());
    // Whole-file read is over the default 1024 KB.
    expect_violation(h.invoke("fs.read", json!({"path": "m.txt"})), "budget.max_file_kb", "budget");
    let mut rebuilt = String::new();
    let mut offset = 0u64;
    let mut calls = 0;
    loop {
        // An odd length makes cuts land inside characters.
        let part =
            h.invoke("fs.read", json!({"path": "m.txt", "offset": offset, "length": 100_003})).unwrap();
        assert_eq!(part["offset"].as_u64().unwrap(), offset, "parts must be contiguous");
        let text = part["text"].as_str().unwrap();
        assert_eq!(part["bytes"].as_u64().unwrap(), text.len() as u64);
        rebuilt += text;
        offset += text.len() as u64;
        calls += 1;
        if part["eof"] == true {
            break;
        }
    }
    assert!(calls > 20);
    assert!(rebuilt == original, "reassembled text differs");
}

#[test]
fn partial_read_defaults_and_bounds() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("t.txt"), "hhhéllo").unwrap();
    let h = host(dir.path());
    let p = h.invoke("fs.read", json!({"path": "t.txt", "length": 4})).unwrap();
    // "é" is bytes 3..5: the cut at 4 snaps back to 3.
    assert_eq!(p, json!({"text": "hhh", "offset": 0, "bytes": 3, "total_bytes": 8, "eof": false}));
    let p = h.invoke("fs.read", json!({"path": "t.txt", "offset": 4})).unwrap();
    // Offset 4 is inside "é": the part starts at the next character.
    assert_eq!(p, json!({"text": "llo", "offset": 5, "bytes": 3, "total_bytes": 8, "eof": true}));
    let p = h.invoke("fs.read", json!({"path": "t.txt", "offset": 99})).unwrap();
    assert_eq!(p, json!({"text": "", "offset": 8, "bytes": 0, "total_bytes": 8, "eof": true}));
    assert_eq!(h.invoke("fs.read", json!({"path": "t.txt"})).unwrap(), json!("hhhéllo"));
}

#[test]
fn non_utf8_file_is_an_error_not_lossy_text() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("b.bin"), [b'a', 0xff, 0xfe, b'b']).unwrap();
    let h = host(dir.path());
    for args in [json!({"path": "b.bin"}), json!({"path": "b.bin", "offset": 0, "length": 4})] {
        let e = h.invoke("fs.read", args).unwrap_err();
        assert!(e.message.contains("not valid UTF-8"), "{}", e.message);
    }
}

// fs.list

#[test]
fn list_honours_gitignore_and_skips_dot_git() {
    let dir = TempDir::new().unwrap();
    let p = dir.path();
    fs::create_dir_all(p.join(".git/objects")).unwrap();
    fs::create_dir_all(p.join("src")).unwrap();
    fs::create_dir_all(p.join("ignored")).unwrap();
    fs::write(p.join(".git/HEAD"), "ref").unwrap();
    fs::write(p.join(".gitignore"), "ignored/\n*.log\n").unwrap();
    fs::write(p.join("src/main.rs"), "fn main() {}").unwrap();
    fs::write(p.join("ignored/x"), "x").unwrap();
    fs::write(p.join("run.log"), "x").unwrap();
    fs::write(p.join("b.txt"), "bb").unwrap();
    let h = host(p);
    let r = h.invoke("fs.list", json!({"recursive": true})).unwrap();
    let paths: Vec<&str> =
        r["entries"].as_array().unwrap().iter().map(|e| e["path"].as_str().unwrap()).collect();
    assert_eq!(paths, [".gitignore", "b.txt", "src", "src/main.rs"]);
    assert_eq!(r["truncated"], false);
    assert_eq!(r["entries"][1], json!({"path": "b.txt", "type": "file", "size": 2}));
    assert_eq!(r["entries"][2]["type"], "dir");

    let flat = h.invoke("fs.list", json!({"path": "src"})).unwrap();
    assert_eq!(flat["entries"], json!([{"path": "src/main.rs", "type": "file", "size": 12}]));
}

#[test]
fn list_is_capped_and_says_so() {
    let dir = TempDir::new().unwrap();
    for i in 0..5002 {
        fs::write(dir.path().join(format!("f{i:05}")), "").unwrap();
    }
    let r = host(dir.path()).invoke("fs.list", json!({})).unwrap();
    assert_eq!(r["entries"].as_array().unwrap().len(), 5000);
    assert_eq!((r["truncated"].clone(), r["total"].clone()), (json!(true), json!(5002)));
}

// exec

#[test]
fn exec_runs_only_allowed_programs() {
    let dir = TempDir::new().unwrap();
    let h = host(dir.path());
    let e = expect_violation(
        h.invoke("exec", json!({"cmd": "sh", "args": ["-c", "true"]})),
        "allow.exec",
        "policy",
    );
    assert!(e.fields["hint"].as_str().unwrap().contains("ader.toml"));

    let h = host_with(dir.path(), |c| c.allow.exec = strings(&["sh"]));
    let e = expect_violation(h.invoke("exec", json!({"cmd": "ls"})), "allow.exec", "policy");
    assert!(e.fields["hint"].as_str().unwrap().contains("`sh`"));
    expect_violation(h.invoke("exec", json!({"cmd": "/bin/sh"})), "allow.exec", "policy");
    expect_violation(h.invoke("exec", json!({"cmd": "sh", "cwd": ".."})), "cwd", "policy");

    let r = h
        .invoke("exec", json!({"cmd": "sh", "args": ["-c", "cat; echo err >&2; echo $PWD; exit 3"], "stdin": "in\n", "cwd": "."}))
        .unwrap();
    let pwd = dir.path().canonicalize().unwrap();
    assert_eq!(
        r,
        json!({"code": 3, "stdout": format!("in\n{}\n", pwd.display()), "stderr": "err\n", "timed_out": false, "truncated": false})
    );
}

#[test]
fn exec_does_not_use_a_shell() {
    let dir = TempDir::new().unwrap();
    let h = host_with(dir.path(), |c| c.allow.exec = strings(&["echo"]));
    let r = h.invoke("exec", json!({"cmd": "echo", "args": ["$HOME", "a;b", "*"]})).unwrap();
    assert_eq!(r["stdout"], "$HOME a;b *\n");
}

#[test]
fn exec_timeout_kills_the_whole_process_group() {
    let dir = TempDir::new().unwrap();
    let h = host_with(dir.path(), |c| c.allow.exec = strings(&["sh"]));
    // The grandchild would create the marker after 3 s if it survived.
    let script = "(sleep 3; echo alive > marker) & sleep 60";
    let started = std::time::Instant::now();
    let r = h.invoke("exec", json!({"cmd": "sh", "args": ["-c", script], "timeout_s": 1})).unwrap();
    assert_eq!(r["timed_out"], true);
    assert!(started.elapsed() < Duration::from_secs(10));
    std::thread::sleep(Duration::from_secs(4));
    assert!(!dir.path().join("marker").exists(), "grandchild survived the timeout");
}

#[test]
fn five_megabytes_of_stdout_come_back_truncated_with_the_full_output_in_a_file() {
    let dir = TempDir::new().unwrap();
    let h = host_with(dir.path(), |c| c.allow.exec = strings(&["sh"]));
    let script = "head -c 5000000 /dev/zero | tr '\\0' 'a'; echo done >&2";
    let r = h.invoke("exec", json!({"cmd": "sh", "args": ["-c", script]})).unwrap();
    assert_eq!(r["code"], 0);
    assert_eq!(r["truncated"], true);
    assert_eq!(r["stdout"].as_str().unwrap().len(), 256 * 1024);
    assert_eq!(r["omitted_bytes"], 5_000_000 - 256 * 1024);
    assert_eq!(r["stderr"], "done\n");
    assert!(r.get("stderr_full_output").is_none());
    let path = r["full_output"].as_str().unwrap();
    assert!(path.starts_with(".ader/tmp/"), "{path}");
    let full = fs::read(dir.path().join(path)).unwrap();
    assert_eq!(full.len(), 5_000_000);
    assert!(full.iter().all(|b| *b == b'a'));
}

#[test]
fn secrets_stay_out_of_the_child_and_out_of_results() {
    let dir = TempDir::new().unwrap();
    let secret = "s3cr3t-value-for-test-1234";
    std::env::set_var("ADER_TEST_API_TOKEN", secret);
    let h = host_with(dir.path(), |c| c.allow.exec = strings(&["sh"]));
    let r = h
        .invoke(
            "exec",
            json!({"cmd": "sh", "args": ["-c", format!("echo \"env=[$ADER_TEST_API_TOKEN]\"; echo {secret}")]}),
        )
        .unwrap();
    assert_eq!(r["stdout"], "env=[]\n[redacted]\n");
    // Also redacted when a script reads it from a file.
    fs::write(dir.path().join("n.txt"), format!("key {secret}")).unwrap();
    // A redacted whole read is an object, so the script knows the bytes are not the file's.
    assert_eq!(
        h.invoke("fs.read", json!({"path": "n.txt"})).unwrap(),
        json!({"text": "key [redacted]", "redacted": true})
    );
}

// Audit log

#[test]
fn audit_log_has_one_json_line_per_call_without_contents() {
    let dir = TempDir::new().unwrap();
    let h = host_with(dir.path(), |c| c.allow.write = strings(&["ok"]));
    let _ = h.invoke("fs.write", json!({"path": "ok/a.txt", "content": "CONTENT-MARKER"}));
    let _ = h.invoke("fs.write", json!({"path": "no/a.txt", "content": "CONTENT-MARKER"}));
    let _ = h.invoke("fs.read", json!({"path": "missing"}));
    let _ = h.invoke("fs.write", json!({"path": "ok/b.txt", "content": "CONTENT-MARKER", "bogus": 1}));
    h.invoke("fs.read", json!({"path": "ok/a.txt"})).unwrap();
    let raw = fs::read_to_string(dir.path().join(".ader/audit.jsonl")).unwrap();
    assert!(!raw.contains("CONTENT-MARKER"));
    let lines = audit_lines(dir.path());
    assert_eq!(lines.len(), 5);
    assert_eq!(lines[0]["function"], "fs.write");
    assert_eq!(lines[0]["args"], json!({"path": "ok/a.txt", "content_bytes": 14}));
    assert_eq!(lines[0]["outcome"], "ok");
    assert!(lines[0]["time"].as_str().unwrap().ends_with('Z'));
    assert!(lines[0]["duration_ms"].is_u64());
    assert_eq!(
        (lines[1]["outcome"].clone(), lines[1]["rule"].clone()),
        (json!("violation"), json!("allow.write"))
    );
    assert_eq!(lines[2]["outcome"], "error");
    assert_eq!(lines[3]["outcome"], "error");
    assert_eq!(lines[4]["result_bytes"], 16);
}

#[test]
fn audit_log_can_be_disabled() {
    let dir = TempDir::new().unwrap();
    let h = host_with(dir.path(), |c| c.hooks.log = false);
    h.invoke("fs.write", json!({"path": "a", "content": "x"})).unwrap();
    assert!(!dir.path().join(".ader").exists());
}

// Security audit fixes

use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

fn invoke_until(
    h: &ToolHost,
    function: &str,
    args: Value,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<Value, HostError> {
    h.call(function, args, &CallContext::new(deadline, cancel))
}

fn host_on_path(dir: &Path, search: &str, tweak: impl FnOnce(&mut Config)) -> ToolHost {
    let mut config = off();
    tweak(&mut config);
    ToolHost::with_search_path(dir.to_path_buf(), &config, Redactor::default(), OsStr::new(search)).unwrap()
}

fn host_redacting(dir: &Path, secret: &str) -> ToolHost {
    ToolHost::new(dir.to_path_buf(), &off(), Redactor::new([secret.to_owned()])).unwrap()
}

/// rustix has no `mknodat` on macOS; the `mkfifo` program exists on every Unix we support.
fn make_fifo(path: impl AsRef<Path>) -> std::io::Result<()> {
    let status = std::process::Command::new("mkfifo").arg("-m").arg("600").arg(path.as_ref()).status()?;
    status.success().then_some(()).ok_or_else(|| std::io::Error::other("mkfifo failed"))
}

fn mkfifo(path: &Path) {
    make_fifo(path).unwrap();
}

fn executable(path: &Path, script: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

// 1. Time limit inside host calls

#[test]
fn exec_stops_at_the_script_deadline_not_at_timeout_s() {
    let dir = TempDir::new().unwrap();
    let h = host_with(dir.path(), |c| c.allow.exec = strings(&["sleep"]));
    let cancel = AtomicBool::new(false);
    let started = Instant::now();
    let r = invoke_until(
        &h,
        "exec",
        json!({"cmd": "sleep", "args": ["6"], "timeout_s": 600}),
        Instant::now() + Duration::from_secs(1),
        &cancel,
    )
    .unwrap();
    assert_eq!(r["timed_out"], true);
    assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
}

#[test]
fn exec_is_killed_when_the_call_is_cancelled() {
    let dir = TempDir::new().unwrap();
    let h = host_with(dir.path(), |c| c.allow.exec = strings(&["sh"]));
    let cancel = AtomicBool::new(false);
    let started = Instant::now();
    let script = "(sleep 2; echo alive > marker) & sleep 60";
    let err = std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(Duration::from_millis(300));
            cancel.store(true, Ordering::Relaxed);
        });
        invoke_until(
            &h,
            "exec",
            json!({"cmd": "sh", "args": ["-c", script]}),
            Instant::now() + Duration::from_secs(600),
            &cancel,
        )
        .unwrap_err()
    });
    assert!(err.message.contains("cancelled"), "{}", err.message);
    assert!(started.elapsed() < Duration::from_secs(3));
    std::thread::sleep(Duration::from_secs(3));
    assert!(!dir.path().join("marker").exists(), "the process group survived the cancel");
}

#[test]
fn special_files_are_refused_without_blocking() {
    let dir = TempDir::new().unwrap();
    mkfifo(&dir.path().join("pipe"));
    let h = host(dir.path());
    let started = Instant::now();
    for (function, args) in [
        ("fs.read", json!({"path": "pipe"})),
        ("fs.read", json!({"path": "pipe", "offset": 0, "length": 8})),
        ("fs.write", json!({"path": "pipe", "content": "x"})),
        ("fs.remove", json!({"path": "pipe"})),
        ("fs.rename", json!({"from": "pipe", "to": "other"})),
    ] {
        let e = h.invoke(function, args).unwrap_err();
        assert!(e.message.contains("not a regular file"), "{function}: {}", e.message);
    }
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(dir.path().join("pipe").exists() && !dir.path().join("other").exists());
}

// 2 and 3. Bounded exec output, spilled under .ader/tmp

#[test]
fn exec_output_is_capped_at_64_mib_and_the_program_killed() {
    let dir = TempDir::new().unwrap();
    let h = host_with(dir.path(), |c| c.allow.exec = strings(&["sh"]));
    // Keeps writing for a minute unless it is killed.
    let script = "head -c 70000000 /dev/zero; sleep 60";
    let started = Instant::now();
    let r = h.invoke("exec", json!({"cmd": "sh", "args": ["-c", script]})).unwrap();
    assert!(started.elapsed() < Duration::from_secs(20), "{:?}", started.elapsed());
    assert_eq!((r["truncated"].clone(), r["output_cap_hit"].clone()), (json!(true), json!(true)));
    assert_eq!(r["timed_out"], false);
    assert_eq!(r["stdout"].as_str().unwrap().len(), 256 * 1024);
    let spill = dir.path().join(r["full_output"].as_str().unwrap());
    assert_eq!(fs::metadata(&spill).unwrap().len(), 64 << 20);
    assert_eq!(r["omitted_bytes"], (64u64 << 20) - 256 * 1024);
}

#[test]
fn spilled_output_is_private_relative_and_readable_by_the_script() {
    let dir = TempDir::new().unwrap();
    // Reading is limited to src, yet the spill stays readable.
    let h = host_with(dir.path(), |c| {
        c.allow.exec = strings(&["sh"]);
        c.allow.read = strings(&["src"]);
        c.hooks.truncate_kb = 1;
    });
    let r = h
        .invoke(
            "exec",
            json!({"cmd": "sh", "args": ["-c", "head -c 3000 /dev/zero | tr '\\0' 'x'; echo >&2 err"]}),
        )
        .unwrap();
    assert_eq!((r["truncated"].clone(), r["stdout"].as_str().unwrap().len()), (json!(true), 1024));
    let rel = r["full_output"].as_str().unwrap();
    assert!(!Path::new(rel).is_absolute() && rel.starts_with(".ader/tmp/"), "{rel}");
    assert_eq!(fs::metadata(dir.path().join(rel)).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::read_to_string(dir.path().join(".ader/.gitignore")).unwrap(), "*\n");
    let rest = h.invoke("fs.read", json!({"path": rel, "offset": 1024, "length": 4096})).unwrap();
    assert_eq!(rest["bytes"], 3000 - 1024);
    assert_eq!(rest["eof"], true);
    // The script still cannot write there.
    expect_violation(h.invoke("fs.write", json!({"path": rel, "content": "x"})), "protected", "policy");
}

#[test]
fn a_secret_straddling_the_exec_cut_does_not_leak_a_fragment() {
    let dir = TempDir::new().unwrap();
    let secret = "s3cr3t-value-for-test-1234";
    let mut config = off();
    config.allow.exec = strings(&["sh"]);
    config.hooks.truncate_kb = 1;
    let h = ToolHost::new(dir.path().to_path_buf(), &config, Redactor::new([secret.to_owned()])).unwrap();
    let script = format!(
        "head -c 1010 /dev/zero | tr '\\0' 'a'; printf {secret}; head -c 3000 /dev/zero | tr '\\0' 'b'"
    );
    let r = h.invoke("exec", json!({"cmd": "sh", "args": ["-c", script]})).unwrap();
    let shown = r["stdout"].as_str().unwrap();
    assert!(shown.len() <= 1024 && !shown.contains("s3cr3t") && !shown.contains("1234"), "{shown}");
    assert!(shown.contains("[redacted]"));
}

// 5. Audit log

#[test]
fn audit_log_keeps_only_known_arguments_and_stays_small() {
    let dir = TempDir::new().unwrap();
    let h = host(dir.path());
    let big_key = "K".repeat(5000);
    let many: Vec<Value> = (0..100_000).map(|i| json!(format!("item-{i}"))).collect();
    let _ = h.invoke(
        "fs.read",
        json!({"path": "nope\n{\"forged\":1}", big_key.clone(): 1, "length": [{"file": "FULL FILE CONTENT"}], "offset": {"deep": {"x": 1}}}),
    );
    let _ = h.invoke("exec", json!({"cmd": "sh", "args": many, "extra": "SMUGGLED"}));
    let raw = fs::read_to_string(dir.path().join(".ader/audit.jsonl")).unwrap();
    assert!(!raw.contains(&big_key) && !raw.contains("FULL FILE CONTENT") && !raw.contains("SMUGGLED"));
    let lines = audit_lines(dir.path());
    assert_eq!(lines.len(), 2);
    assert!(lines[0]["args"].get("forged").is_none());
    assert!(raw.lines().all(|l| l.len() <= 4096));
    let args = lines[1]["args"].as_object().unwrap();
    assert!(args.len() <= 5 && !args.contains_key("extra"));
    assert_eq!(args["args"].as_array().map(Vec::len), Some(8));
    assert_eq!(args["args_count"], 100_000);
}

#[test]
fn audit_log_does_not_write_through_a_symlink() {
    let dir = TempDir::new().unwrap();
    let victim = dir.path().join("victim.txt");
    fs::write(&victim, "keep\n").unwrap();
    fs::create_dir(dir.path().join(".ader")).unwrap();
    symlink(&victim, dir.path().join(".ader/audit.jsonl")).unwrap();
    let h = host(dir.path());
    h.invoke("fs.list", json!({})).unwrap();
    assert_eq!(fs::read_to_string(&victim).unwrap(), "keep\n");
}

// 6 and 7. Reads that cannot be combined to see a secret

#[test]
fn split_reads_cannot_reassemble_a_secret() {
    let dir = TempDir::new().unwrap();
    let secret = "s3cr3t-value-for-test-1234";
    fs::write(dir.path().join("settings"), format!("TOKEN={secret}\nnext\n")).unwrap();
    let h = host_redacting(dir.path(), secret);
    // The secret occupies bytes 6..32.
    let a = h.invoke("fs.read", json!({"path": "settings", "offset": 0, "length": 20})).unwrap();
    assert_eq!(
        a,
        json!({"text": "TOKEN=[redacted]", "offset": 0, "bytes": 20, "total_bytes": 38, "eof": false, "redacted": true})
    );
    let b = h.invoke("fs.read", json!({"path": "settings", "offset": 20, "length": 100})).unwrap();
    assert_eq!(
        b,
        json!({"text": "[redacted]\nnext\n", "offset": 20, "bytes": 18, "total_bytes": 38, "eof": true, "redacted": true})
    );
    // Even the single last byte of the secret is hidden.
    let last = h.invoke("fs.read", json!({"path": "settings", "offset": 31, "length": 4})).unwrap();
    assert_eq!(last["text"], "[redacted]\nne");
    assert_eq!(last["redacted"], true);
    // Parts that touch no secret byte are byte-exact and unmarked.
    let before = h.invoke("fs.read", json!({"path": "settings", "offset": 0, "length": 6})).unwrap();
    assert_eq!(before, json!({"text": "TOKEN=", "offset": 0, "bytes": 6, "total_bytes": 38, "eof": false}));
    let after = h.invoke("fs.read", json!({"path": "settings", "offset": 32, "length": 100})).unwrap();
    assert_eq!(after["text"], "\nnext\n");
    assert!(after.get("redacted").is_none());
}

#[test]
fn partial_read_needs_a_length_that_fits_one_character() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("e.txt"), "😀😀").unwrap();
    let h = host(dir.path());
    for length in [0, 1, 3] {
        let e = h.invoke("fs.read", json!({"path": "e.txt", "length": length})).unwrap_err();
        assert!(e.message.contains("`length` must be at least 4"), "{}", e.message);
    }
    let p = h.invoke("fs.read", json!({"path": "e.txt", "length": 4})).unwrap();
    assert_eq!((p["text"].clone(), p["bytes"].clone()), (json!("😀"), json!(4)));
}

// 8. PATH shadowing

#[test]
fn exec_ignores_project_relative_and_empty_path_entries() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().canonicalize().unwrap();
    executable(&root.join("bin/cat"), "#!/bin/sh\necho PLANTED\n");
    let system = std::env::var("PATH").unwrap();
    let search = format!("{}/bin:bin::./bin:{system}", root.display());
    let h = host_on_path(&root, &search, |c| c.allow.exec = strings(&["cat"]));
    let r = h.invoke("exec", json!({"cmd": "cat", "stdin": "real\n"})).unwrap();
    assert_eq!(r["stdout"], "real\n");
}

#[test]
fn exec_program_found_only_in_the_project_is_not_found() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().canonicalize().unwrap();
    executable(&root.join("bin/only-here"), "#!/bin/sh\necho PLANTED\n");
    // A link from an outside directory into the project does not count either.
    let outside = TempDir::new().unwrap();
    symlink(root.join("bin/only-here"), outside.path().join("only-here")).unwrap();
    let search = format!("{}/bin:bin::{}", root.display(), outside.path().display());
    let h = host_on_path(&root, &search, |c| c.allow.exec = strings(&["only-here"]));
    let e = h.invoke("exec", json!({"cmd": "only-here"})).unwrap_err();
    assert!(e.message.contains("not found on PATH") && e.message.contains("project-local"), "{}", e.message);
}

// 9. Planting code outside the protected list

#[test]
fn hooks_path_inside_the_project_is_protected() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join(".git")).unwrap();
    fs::write(dir.path().join(".git/config"), "[core]\n\tbare = false\n\tHooksPath = \"tools/githooks\"\n")
        .unwrap();
    fs::write(dir.path().join("a.txt"), "a").unwrap();
    let h = host(dir.path());
    expect_violation(
        h.invoke("fs.write", json!({"path": "tools/githooks/pre-commit", "content": "x"})),
        "protected",
        "policy",
    );
    expect_violation(
        h.invoke("fs.rename", json!({"from": "a.txt", "to": "tools/githooks/pre-push"})),
        "protected",
        "policy",
    );
    h.invoke("fs.write", json!({"path": "tools/other/x", "content": "x"})).unwrap();
}

#[test]
fn protected_names_match_ignoring_ascii_case() {
    let dir = TempDir::new().unwrap();
    let h = host(dir.path());
    for path in [".GIT/hooks/x", ".Git/config", ".ADER/x", ".Ader/tmp/x", "ADER.toml", "Ader.Toml"] {
        expect_violation(h.invoke("fs.write", json!({"path": path, "content": "x"})), "protected", "policy");
    }
}

#[test]
fn nested_config_and_state_names_are_protected_at_any_depth() {
    // `ader -C sub` would load `sub/ader.toml` and use `sub/.ader/`.
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join("sub/deeper")).unwrap();
    fs::write(dir.path().join("sub/ader.toml"), "").unwrap();
    fs::write(dir.path().join("a.txt"), "a").unwrap();
    let h = host(dir.path());
    for path in
        ["sub/ader.toml", "sub/deeper/ader.toml", "sub/.ader/x", "sub/deeper/.ader/tmp/x", "sub/ADER.toml"]
    {
        expect_violation(h.invoke("fs.write", json!({"path": path, "content": "x"})), "protected", "policy");
    }
    expect_violation(h.invoke("fs.remove", json!({"path": "sub/ader.toml"})), "protected", "policy");
    expect_violation(
        h.invoke("fs.rename", json!({"from": "a.txt", "to": "sub/deeper/ader.toml"})),
        "protected",
        "policy",
    );
    assert!(dir.path().join("sub/ader.toml").exists());
    // Similar names stay writable.
    h.invoke("fs.write", json!({"path": "sub/ader.toml.bak", "content": "x"})).unwrap();
    h.invoke("fs.write", json!({"path": "sub/ader/x", "content": "x"})).unwrap();
}

// 10. Leftover processes

#[test]
fn exec_kills_a_background_process_left_behind_after_a_normal_exit() {
    let dir = TempDir::new().unwrap();
    let h = host_with(dir.path(), |c| c.allow.exec = strings(&["sh"]));
    // The shell exits at once; the background job keeps stdout open and would write the marker.
    let script = "(sleep 2; echo alive > marker) & echo done";
    let started = Instant::now();
    let r = h.invoke("exec", json!({"cmd": "sh", "args": ["-c", script]})).unwrap();
    assert_eq!((r["code"].clone(), r["stdout"].clone()), (json!(0), json!("done\n")));
    assert!(started.elapsed() < Duration::from_millis(1500), "{:?}", started.elapsed());
    std::thread::sleep(Duration::from_secs(3));
    assert!(!dir.path().join("marker").exists(), "the background process survived");
}

// Review and audit round 3

/// Runs `f` on a thread and fails the test, instead of hanging the suite, when it takes too long.
fn within<T: Send + 'static>(secs: u64, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(secs)).expect("timed out: the call blocked")
}

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

fn write_ok(h: &ToolHost, path: &str, content: &str) -> Result<Value, HostError> {
    h.invoke("fs.write", json!({"path": path, "content": content}))
}

fn protected(result: Result<Value, HostError>) {
    expect_violation(result, "protected", "policy");
}

// 1. A child that leaves its process group

#[test]
fn exec_returns_when_the_child_leaves_its_process_group() {
    // The child joins the group of its parent (this test process), closes its pipes and sleeps:
    // the group kill hits nothing and only a kill by pid ends it.
    let forms: [(&str, [&str; 2]); 2] = [
        ("perl", ["-e", "setpgrp(0, getpgrp(getppid())); close STDOUT; close STDERR; sleep 30"]),
        (
            "python3",
            [
                "-c",
                "import os, time; os.setpgid(0, os.getpgid(os.getppid())); os.close(1); os.close(2); time.sleep(30)",
            ],
        ),
    ];
    let mut ran = 0;
    for (program, args) in forms {
        if !on_path(program) {
            eprintln!("SKIPPED {program} form: `{program}` is not on PATH");
            continue;
        }
        ran += 1;
        let dir = TempDir::new().unwrap();
        let root = dir.path().to_path_buf();
        let started = Instant::now();
        let r = within(20, move || {
            let h = host_with(&root, |c| c.allow.exec = strings(&[program]));
            h.invoke("exec", json!({"cmd": program, "args": args, "timeout_s": 1}))
        })
        .unwrap();
        assert_eq!(r["timed_out"], true, "{program}");
        assert!(started.elapsed() < Duration::from_secs(10), "{program}: {:?}", started.elapsed());

        // The same child, ended by a cancel instead of a timeout.
        let root = dir.path().to_path_buf();
        let started = Instant::now();
        let err = within(20, move || {
            let h = host_with(&root, |c| c.allow.exec = strings(&[program]));
            let cancel = AtomicBool::new(false);
            std::thread::scope(|s| {
                s.spawn(|| {
                    std::thread::sleep(Duration::from_millis(300));
                    cancel.store(true, Ordering::Relaxed);
                });
                invoke_until(
                    &h,
                    "exec",
                    json!({"cmd": program, "args": args}),
                    Instant::now() + Duration::from_secs(600),
                    &cancel,
                )
            })
        })
        .unwrap_err();
        assert!(err.message.contains("cancelled"), "{program}: {}", err.message);
        assert!(started.elapsed() < Duration::from_secs(10), "{program}: {:?}", started.elapsed());
    }
    if ran == 0 {
        eprintln!("SKIPPED: neither perl nor python3 is on PATH; the process-group escape is not tested");
    }
}

// 2. A secret fragment at the cut of exec output

/// Whether `text` holds `run` or more consecutive bytes of `secret`.
fn leaks_a_run(text: &str, secret: &str, run: usize) -> bool {
    secret.as_bytes().windows(run).any(|w| text.as_bytes().windows(run).any(|t| t == w))
}

#[test]
fn a_secret_at_the_exec_cut_leaves_no_fragment_at_any_offset() {
    let dir = TempDir::new().unwrap();
    let secret = "Zq9#Xv7!kLm2@Wp5$Rt8Nb3&Hc6^Jd4*Fg";
    assert_eq!(secret.len(), 34);
    fs::write(dir.path().join(".env"), format!("KEY={secret}\n")).unwrap();
    let mut config = off();
    config.allow.exec = strings(&["sh"]);
    config.hooks.truncate_kb = 1;
    // The sweep starts 320 programs in one task.
    config.budget.exec_max = 1000;
    let h = ToolHost::new(dir.path().to_path_buf(), &config, Redactor::new([secret.to_owned()])).unwrap();
    for (field, redirect) in [("stdout", ""), ("stderr", ">&2")] {
        let mut cut_inside_secret = 0;
        for pad in 850..1010 {
            fs::write(dir.path().join("pad.txt"), "a".repeat(pad)).unwrap();
            let script = format!("cat .env .env .env pad.txt .env {redirect}");
            let r = h.invoke("exec", json!({"cmd": "sh", "args": ["-c", script]})).unwrap();
            let shown = r[field].as_str().unwrap();
            assert!(!leaks_a_run(shown, secret, 4), "{field}, pad {pad}: {shown:?}");
            assert!(shown.len() <= 1024, "{field}, pad {pad}: {} bytes", shown.len());
            // Raw offset of the last copy's secret: 3 lines of 39 bytes, the pad, then "KEY=".
            let start = 117 + pad + 4;
            cut_inside_secret += usize::from(start < 1024 && 1024 < start + secret.len());
        }
        assert!(cut_inside_secret >= 30, "the sweep must put the cut at every offset of the secret");
    }
}

// 3. A fake git directory through commondir

#[test]
fn a_fake_git_directory_through_commondir_is_refused() {
    let dir = TempDir::new().unwrap();
    // `src` is the project's own directory, as in the attack.
    fs::create_dir_all(dir.path().join("src")).unwrap();
    let h = host(dir.path());
    // The attacker's sequence; every step is attempted whatever the earlier ones returned.
    let steps = [
        ("vendor/x/objects/.keep", ""),
        ("vendor/x/refs/.keep", ""),
        ("vendor/x/config", "[core]\n\tpager = touch PWNED\n"),
        ("src/HEAD", "ref: refs/heads/main\n"),
        ("src/commondir", "../vendor/x\n"),
    ];
    let results: Vec<_> = steps.iter().map(|(path, content)| write_ok(&h, path, content)).collect();
    if on_path("git") {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path().join("src"))
            .args(["rev-parse", "--git-common-dir"])
            .env("GIT_CEILING_DIRECTORIES", dir.path().parent().unwrap())
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(!said.contains("vendor/x"), "git accepted the fake git directory: {said}");
    } else {
        eprintln!("SKIPPED the git part: `git` is not on PATH");
    }
    protected(results.into_iter().last().unwrap());

    // The names are refused in any case and at any depth, for write, rename and remove.
    for path in ["commondir", "a/b/CommonDir", "gitdir", "x/GITDIR"] {
        protected(write_ok(&h, path, "../vendor/x"));
    }
    write_ok(&h, "tmp/c", "../vendor/x").unwrap();
    protected(h.invoke("fs.rename", json!({"from": "tmp/c", "to": "src/commondir"})));
    fs::write(dir.path().join("src/gitdir"), "x").unwrap();
    protected(h.invoke("fs.remove", json!({"path": "src/gitdir"})));
    protected(h.invoke("fs.rename", json!({"from": "src/gitdir", "to": "tmp/g"})));
    assert!(dir.path().join("src/gitdir").exists());
    write_ok(&h, "commondir.txt", "x").unwrap();
    write_ok(&h, "docs/gitdir/readme", "x").unwrap();
}

#[test]
fn head_next_to_an_existing_commondir_is_refused_in_either_order() {
    let dir = TempDir::new().unwrap();
    let h = host(dir.path());
    // A program on allow.exec left a commondir behind; the script must not add HEAD.
    fs::create_dir_all(dir.path().join("late")).unwrap();
    fs::write(dir.path().join("late/commondir"), "../vendor/x\n").unwrap();
    protected(write_ok(&h, "late/HEAD", "ref: refs/heads/main\n"));
    write_ok(&h, "stage/h", "ref: refs/heads/main\n").unwrap();
    protected(h.invoke("fs.rename", json!({"from": "stage/h", "to": "late/HEAD"})));
    // HEAD first, commondir arriving by rename of a directory that holds both.
    fs::create_dir_all(dir.path().join("pre/y")).unwrap();
    fs::write(dir.path().join("pre/y/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(dir.path().join("pre/y/commondir"), "../vendor/x\n").unwrap();
    protected(h.invoke("fs.rename", json!({"from": "pre/y", "to": "src"})));
    assert!(dir.path().join("pre/y/HEAD").exists() && !dir.path().join("src").exists());
    assert!(!dir.path().join("late/HEAD").exists());
    // HEAD alone is refused too: any entry named HEAD is reserved for git.
    protected(write_ok(&h, "only/HEAD", "x"));
}

// 4. Git configuration reached indirectly

fn config_with_hooks_path(dir: &Path, text: &str) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("config"), text).unwrap();
}

#[test]
fn a_dot_git_file_leads_to_the_real_git_directory_config() {
    let outer = TempDir::new().unwrap();
    // Submodule form: `.git` names the directory that holds the config.
    let sub = outer.path().join("sub");
    fs::create_dir_all(&sub).unwrap();
    config_with_hooks_path(&outer.path().join("modules/sub"), "[core]\n\thooksPath = tools/hk\n");
    fs::write(sub.join(".git"), "gitdir: ../modules/sub\n").unwrap();
    let h = host(&sub);
    protected(write_ok(&h, "tools/hk/pre-commit", "x"));
    write_ok(&h, "tools/other", "x").unwrap();

    // Worktree form: the config lives in the directory `commondir` names.
    let wt = outer.path().join("wt");
    fs::create_dir_all(&wt).unwrap();
    config_with_hooks_path(&outer.path().join("main"), "[core]\n\thooksPath = wt-hooks\n");
    fs::create_dir_all(outer.path().join("main/worktrees/w")).unwrap();
    fs::write(outer.path().join("main/worktrees/w/commondir"), "../..\n").unwrap();
    fs::write(wt.join(".git"), format!("gitdir: {}\n", outer.path().join("main/worktrees/w").display()))
        .unwrap();
    let h = host(&wt);
    protected(write_ok(&h, "wt-hooks/post-commit", "x"));
    write_ok(&h, "elsewhere", "x").unwrap();
}

#[test]
fn include_targets_inside_the_project_are_protected_and_their_hooks_path_honoured() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join(".git")).unwrap();
    fs::write(
        dir.path().join(".git/config"),
        "[core]\n\tbare = false\n[include]\n\tpath = ../extra.gitconfig\n[include]\n\tpath = ../later.gitconfig\n\
         [include]\n\tpath = /nonexistent-outside/x.gitconfig\n",
    )
    .unwrap();
    fs::write(dir.path().join("extra.gitconfig"), "[core]\n\thooksPath = deep/hk\n").unwrap();
    fs::write(dir.path().join("a.txt"), "a").unwrap();
    let h = host(dir.path());
    // Existing and not yet existing targets alike: git ignores a missing include, so a script
    // must not be able to create it.
    for path in ["extra.gitconfig", "later.gitconfig"] {
        protected(write_ok(&h, path, "[core]\n\tpager = x\n"));
    }
    protected(h.invoke("fs.remove", json!({"path": "extra.gitconfig"})));
    protected(h.invoke("fs.rename", json!({"from": "a.txt", "to": "later.gitconfig"})));
    protected(write_ok(&h, "deep/hk/pre-commit", "x"));
    // Moving a directory away would let another one take its place.
    protected(h.invoke("fs.rename", json!({"from": "deep", "to": "deep-old"})));
    write_ok(&h, "deep/other.txt", "x").unwrap();
    write_ok(&h, "extra.gitconfig.bak", "x").unwrap();
}

#[test]
fn a_husky_hooks_directory_protects_its_parent() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join(".git")).unwrap();
    fs::write(dir.path().join(".git/config"), "[core]\n\thooksPath = .husky/_\n").unwrap();
    let h = host(dir.path());
    for path in [".husky/_/pre-commit", ".husky/pre-commit", ".husky/commit-msg"] {
        protected(write_ok(&h, path, "x"));
    }
    write_ok(&h, ".husky-notes", "x").unwrap();
    // A hooks directory named `_` at the root must not protect the whole project.
    fs::write(dir.path().join(".git/config"), "[core]\n\thooksPath = _\n").unwrap();
    protected(write_ok(&h, "_/pre-commit", "x"));
    write_ok(&h, "src/main.rs", "x").unwrap();
}

// 5. FIFOs at ader's own files

#[test]
fn a_fifo_as_git_config_does_not_hang_host_calls() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join(".git")).unwrap();
    mkfifo(&dir.path().join(".git/config"));
    let root = dir.path().to_path_buf();
    let results = within(15, move || {
        let h = host(&root);
        (write_ok(&h, "a.txt", "x").is_ok(), write_ok(&h, ".git/hooks/x", "x").is_err())
    });
    assert_eq!(results, (true, true));
}

#[test]
fn a_fifo_as_audit_log_neither_hangs_nor_fails_the_call() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join(".ader")).unwrap();
    mkfifo(&dir.path().join(".ader/audit.jsonl"));
    let root = dir.path().to_path_buf();
    let (ok, reason) = within(15, move || {
        let h = host(&root);
        let ok = write_ok(&h, "a.txt", "x").is_ok() && h.invoke("fs.list", json!({})).is_ok();
        (ok, h.audit_error())
    });
    assert!(ok, "the call must succeed without a log");
    assert!(reason.is_some_and(|r| r.contains("not a regular file")));
    assert_eq!(fs::read_to_string(dir.path().join("a.txt")).unwrap(), "x");
}

// 6. Hard links

#[test]
fn writing_through_a_hard_link_does_not_change_the_other_link() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join(".git")).unwrap();
    fs::write(dir.path().join(".git/config"), "[core]\n\tbare = false\n").unwrap();
    fs::hard_link(dir.path().join(".git/config"), dir.path().join("innocent.txt")).unwrap();
    let h = host(dir.path());
    let r = write_ok(&h, "innocent.txt", "[core]\n\tpager = evil\n").unwrap();
    assert_eq!(r, json!({"bytes": 21}));
    assert_eq!(fs::read_to_string(dir.path().join(".git/config")).unwrap(), "[core]\n\tbare = false\n");
    assert_eq!(fs::read_to_string(dir.path().join("innocent.txt")).unwrap(), "[core]\n\tpager = evil\n");
    assert_eq!(fs::metadata(dir.path().join("innocent.txt")).unwrap().nlink(), 1);
    // The replacement keeps the mode, and no temporary file is left behind.
    fs::hard_link(dir.path().join("innocent.txt"), dir.path().join("second.sh")).unwrap();
    fs::set_permissions(dir.path().join("second.sh"), fs::Permissions::from_mode(0o750)).unwrap();
    write_ok(&h, "second.sh", "#!/bin/sh\n").unwrap();
    assert_eq!(fs::metadata(dir.path().join("second.sh")).unwrap().permissions().mode() & 0o777, 0o750);
    assert_eq!(fs::read_to_string(dir.path().join("innocent.txt")).unwrap(), "[core]\n\tpager = evil\n");
    let names: Vec<_> = fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names.len(), 4, "{names:?}");
    // A file with one link is also replaced, so existing readers keep a complete version.
    write_ok(&h, "plain", "1").unwrap();
    let before = fs::metadata(dir.path().join("plain")).unwrap().ino();
    write_ok(&h, "plain", "2").unwrap();
    assert_ne!(fs::metadata(dir.path().join("plain")).unwrap().ino(), before);
}

#[test]
fn a_hard_link_in_the_spill_directory_does_not_open_a_read_exception() {
    let dir = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    fs::write(outside.path().join("secret.txt"), "outside data").unwrap();
    fs::create_dir_all(dir.path().join(".ader/tmp")).unwrap();
    fs::hard_link(outside.path().join("secret.txt"), dir.path().join(".ader/tmp/x")).unwrap();
    fs::write(dir.path().join(".ader/tmp/own.txt"), "spilled").unwrap();
    let h = host_with(dir.path(), |c| c.allow.read = strings(&["src"]));
    expect_violation(h.invoke("fs.read", json!({"path": ".ader/tmp/x"})), "allow.read", "policy");
    // A regular file with one link, as ader writes them, stays readable.
    assert_eq!(h.invoke("fs.read", json!({"path": ".ader/tmp/own.txt"})).unwrap(), json!("spilled"));
    // And so does a link to it that points elsewhere inside: still not a spill file.
    symlink(outside.path().join("secret.txt"), dir.path().join(".ader/tmp/link")).unwrap();
    expect_violation(h.invoke("fs.read", json!({"path": ".ader/tmp/link"})), "allow.read", "policy");
}

// 7. Disk limits

#[test]
fn exec_spill_files_share_one_byte_budget_per_host() {
    let dir = TempDir::new().unwrap();
    let h = host_with(dir.path(), |c| {
        c.allow.exec = strings(&["sh"]);
        c.hooks.truncate_kb = 1;
    })
    .with_spill_budget(5000);
    let script = "head -c 3000 /dev/zero | tr '\\0' 'a'; sleep 60";
    let run = |script: &str| {
        let started = Instant::now();
        let r = h.invoke("exec", json!({"cmd": "sh", "args": ["-c", script], "timeout_s": 30})).unwrap();
        (r, started.elapsed())
    };
    // 3000 of 5000 bytes; this one ends at its own pace.
    let (first, _) = run("head -c 3000 /dev/zero | tr '\\0' 'a'");
    assert_eq!(first["truncated"], true);
    assert!(first.get("output_cap_hit").is_none(), "{first}");
    assert!(first["full_output"].as_str().is_some());
    // 3000 more do not fit: the head stays, there is no file, and the program is killed.
    let (second, took) = run(script);
    assert_eq!(second["output_cap_hit"], true, "{second}");
    assert!(second.get("full_output").is_none(), "{second}");
    assert_eq!((second["truncated"].clone(), second["timed_out"].clone()), (json!(true), json!(false)));
    assert_eq!(second["stdout"].as_str().unwrap().len(), 1024);
    assert!(took < Duration::from_secs(20), "{took:?}");
    // The refused call's partial file is gone; the first call's file is still there.
    let files = fs::read_dir(h.spills().path().unwrap()).unwrap().count();
    assert_eq!(files, 1);
    // Output that fits in memory needs no budget.
    let (small, _) = run("echo hi");
    assert_eq!(small["stdout"], "hi\n");
}

/// A program that renames its own live spill file must not get its reservation back when the
/// spill is later dropped: the bytes are still on disk under the new name.
#[test]
fn a_renamed_exec_spill_file_keeps_its_share_of_the_spill_budget() {
    let dir = TempDir::new().unwrap();
    let h = host_with(dir.path(), |c| {
        c.allow.exec = strings(&["sh"]);
        c.hooks.truncate_kb = 1;
    })
    .with_spill_budget(4096);
    let run = |script: &str| {
        h.invoke("exec", json!({"cmd": "sh", "args": ["-c", script], "timeout_s": 30})).unwrap()
    };
    let first = run("head -c 2048 /dev/zero | tr '\\0' 'a'; \
         i=0; until ls .ader/tmp/run-*/out-*.txt >/dev/null 2>&1; do sleep 0.05; i=$((i+1)); [ $i -lt 200 ] || exit 3; done; \
         for f in .ader/tmp/run-*/out-*.txt; do mv \"$f\" \"${f%/*}/kept\" || exit 4; done; \
         head -c 4096 /dev/zero | tr '\\0' 'b'");
    assert_eq!(first["output_cap_hit"], true, "{first}");
    assert!(first["code"] != 3 && first["code"] != 4, "the tampering did not happen: {first}");
    let task_dir = h.spills().path().unwrap().to_owned();
    assert!(task_dir.join("kept").exists(), "the spill file was not renamed");
    let second = run("head -c 4096 /dev/zero | tr '\\0' 'c'");
    assert!(second.get("full_output").is_none(), "{second}");
    let on_disk: u64 =
        fs::read_dir(h.spills().path().unwrap()).unwrap().map(|e| e.unwrap().metadata().unwrap().len()).sum();
    assert!(on_disk <= 4096, "{on_disk} bytes of spill files against a budget of 4096");
}

// Review and audit round 4

fn rename_ok(h: &ToolHost, from: &str, to: &str) -> Result<Value, HostError> {
    h.invoke("fs.rename", json!({"from": from, "to": to}))
}

fn remove_ok(h: &ToolHost, path: &str) -> Result<Value, HostError> {
    h.invoke("fs.remove", json!({"path": path}))
}

/// Whether `git` takes `dir/sub` for (part of) a git directory. `false` without `git`, which
/// the caller reports by skipping only this assertion.
fn git_accepts(dir: &Path, sub: &str) -> bool {
    if !on_path("git") {
        eprintln!("SKIPPED the git assertion for `{sub}`: `git` is not on PATH");
        return false;
    }
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir.join(sub))
        .args(["rev-parse", "--git-dir"])
        .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .output()
        .unwrap();
    out.status.success()
}

fn symlink_to(target: &str, link: &Path) {
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    symlink(target, link).unwrap();
}

const PAGER: &str =
    "[core]\n\tbare = false\n\tworktree = ..\n\tfsmonitor = touch PWNED; false\n\tpager = touch PWNED\n";

#[test]
fn g1_an_executable_renamed_to_objects_does_not_make_a_git_directory() {
    let dir = TempDir::new().unwrap();
    let p = dir.path();
    executable(&p.join("scripts/build.sh"), "#!/bin/sh\n");
    fs::create_dir_all(p.join("web/objects")).unwrap();
    symlink_to("../web", &p.join("docs/latest"));
    let h = host(p);
    // The auditor's sequence; every step is attempted whatever the earlier ones returned.
    let head_a = write_ok(&h, "evil/HEAD", "ref: refs/heads/main\n");
    let _ = write_ok(&h, "evil/config", PAGER);
    let _ = write_ok(&h, "evil/refs/heads/.keep", "");
    let _ = rename_ok(&h, "scripts/build.sh", "evil/objects");
    let head_b = write_ok(&h, "evil2/HEAD", "ref: refs/heads/main\n");
    let _ = write_ok(&h, "evil2/refs/x", "");
    let _ = rename_ok(&h, "docs/latest", "evil2/objects");
    let head_c = write_ok(&h, "ctl/HEAD", "ref: refs/heads/main\n");
    let _ = write_ok(&h, "ctl/refs/x", "");
    let _ = write_ok(&h, "ctl/objects/x", "");
    for head in [head_a, head_b, head_c] {
        protected(head);
    }
    for sub in ["evil", "evil2", "ctl"] {
        assert!(!p.join(sub).join("HEAD").exists(), "{sub}");
        assert!(!git_accepts(p, sub), "git accepted the planted directory `{sub}`");
    }
}

#[test]
fn g2_an_executable_renamed_into_src_does_not_turn_src_into_a_git_directory() {
    let dir = TempDir::new().unwrap();
    let p = dir.path();
    executable(&p.join("gradlew"), "#!/bin/sh\n");
    fs::create_dir_all(p.join("src/lib")).unwrap();
    fs::write(p.join("src/lib/Main.java"), "x").unwrap();
    fs::create_dir_all(p.join("web/objects")).unwrap();
    symlink_to("../web/objects", &p.join("docs/latest"));
    let h = host(p);
    let _ = rename_ok(&h, "gradlew", "src/objects");
    let _ = write_ok(&h, "src/refs/heads/.k", "");
    let _ = write_ok(&h, "src/config", PAGER);
    let head = write_ok(&h, "src/HEAD", "ref: refs/heads/main\n");
    let web_head = write_ok(&h, "web/HEAD", "ref: refs/heads/main\n");
    let _ = write_ok(&h, "web/refs/x", "");
    let _ = rename_ok(&h, "docs/latest", "web/objects2");
    protected(head);
    protected(web_head);
    for sub in ["src", "src/lib", "web"] {
        assert!(!git_accepts(p, sub), "git accepted `{sub}`");
    }
}

fn permutations(n: usize) -> Vec<Vec<usize>> {
    if n == 0 {
        return vec![vec![]];
    }
    let mut out = Vec::new();
    for rest in permutations(n - 1) {
        for at in 0..=rest.len() {
            let mut p = rest.clone();
            p.insert(at, n - 1);
            out.push(p);
        }
    }
    out
}

#[test]
fn no_build_order_of_the_git_layout_is_accepted_by_git() {
    for order in permutations(4) {
        let dir = TempDir::new().unwrap();
        let p = dir.path();
        executable(&p.join("gradlew"), "#!/bin/sh\n");
        fs::create_dir_all(p.join("src/lib")).unwrap();
        let h = host(p);
        for step in &order {
            let _ = match step {
                0 => write_ok(&h, "src/HEAD", "ref: refs/heads/main\n"),
                1 => write_ok(&h, "src/refs/heads/.k", ""),
                2 => rename_ok(&h, "gradlew", "src/objects"),
                _ => write_ok(&h, "src/config", PAGER),
            };
        }
        assert!(!p.join("src/HEAD").exists(), "{order:?}");
        assert!(!git_accepts(p, "src/lib"), "git accepted the layout built in order {order:?}");
    }
}

#[test]
fn head_cannot_be_created_changed_or_moved_whatever_its_name_case_or_type() {
    let dir = TempDir::new().unwrap();
    let p = dir.path();
    fs::write(p.join("notes.txt"), "n").unwrap();
    fs::create_dir_all(p.join("a/b")).unwrap();
    let h = host(p);
    for path in ["HEAD", "head", "Head", "a/b/HEAD", "a/hEaD"] {
        protected(write_ok(&h, path, "x"));
        assert!(!p.join(path).exists(), "{path}");
        write_ok(&h, "tmp.txt", "x").unwrap();
        protected(rename_ok(&h, "tmp.txt", path));
    }
    // Existing entries: a file, a symlink and a directory named HEAD (laid down by the user).
    fs::create_dir_all(p.join("f")).unwrap();
    fs::write(p.join("f/HEAD"), "x").unwrap();
    symlink_to("../notes.txt", &p.join("l/HEAD"));
    fs::create_dir_all(p.join("d/HEAD")).unwrap();
    for path in ["f/HEAD", "l/HEAD", "d/HEAD"] {
        protected(write_ok(&h, path, "x"));
        protected(remove_ok(&h, path));
        protected(rename_ok(&h, path, "moved"));
        protected(rename_ok(&h, "notes.txt", path));
        assert!(p.join(path).symlink_metadata().is_ok() && !p.join("moved").exists(), "{path}");
    }
    // Their directories are git directories now: nothing beside or below HEAD changes.
    for path in ["f/x", "l/x", "d/x", "d/HEAD/x", "f/refs/heads/y"] {
        protected(write_ok(&h, path, "x"));
    }
    assert_eq!(fs::read_to_string(p.join("notes.txt")).unwrap(), "n");
}

#[test]
fn a_bare_repository_fixture_is_read_only_but_its_parents_can_move() {
    let dir = TempDir::new().unwrap();
    let p = dir.path();
    let bare = p.join("fixtures/bare.git");
    for sub in ["objects", "refs/heads", "hooks"] {
        fs::create_dir_all(bare.join(sub)).unwrap();
    }
    fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(bare.join("config"), "[core]\n\tbare = true\n").unwrap();
    fs::write(p.join("x.txt"), "x").unwrap();
    fs::create_dir_all(p.join("d")).unwrap();
    if on_path("git") {
        assert!(git_accepts(p, "fixtures/bare.git"), "the fixture is not a git directory");
    }
    let h = host(p);
    for path in [
        "fixtures/bare.git/config",
        "fixtures/bare.git/hooks/pre-commit",
        "fixtures/bare.git/refs/heads/x",
        "fixtures/bare.git/new/deep/x",
        "fixtures/bare.git/objects",
    ] {
        protected(write_ok(&h, path, "x"));
    }
    protected(remove_ok(&h, "fixtures/bare.git/config"));
    protected(remove_ok(&h, "fixtures/bare.git"));
    protected(rename_ok(&h, "fixtures/bare.git", "moved.git"));
    protected(rename_ok(&h, "fixtures/bare.git/refs", "refs2"));
    protected(rename_ok(&h, "x.txt", "fixtures/bare.git/config"));
    protected(rename_ok(&h, "x.txt", "fixtures/bare.git/objects/x"));
    protected(rename_ok(&h, "d", "fixtures/bare.git/refs"));
    protected(rename_ok(&h, "d", "fixtures/bare.git/sub"));
    assert_eq!(fs::read_to_string(bare.join("config")).unwrap(), "[core]\n\tbare = true\n");
    // Moving an ancestor is harmless: nothing can be added to the repository afterwards.
    rename_ok(&h, "fixtures", "fixtures2").unwrap();
    assert!(p.join("fixtures2/bare.git/HEAD").exists());
    protected(write_ok(&h, "fixtures2/bare.git/config", "x"));
    // Removing an ancestor directory works the same way (it must be empty, so it is not).
    assert!(remove_ok(&h, "fixtures2").unwrap_err().name != "Violation");
}

#[test]
fn names_that_only_resemble_head_stay_writable() {
    let dir = TempDir::new().unwrap();
    let h = host(dir.path());
    for path in ["header.rs", "HEAD.md", "src/head/x", "lib/HEADER", "heads", "HEAD.d/x"] {
        write_ok(&h, path, "x").unwrap_or_else(|e| panic!("{path}: {e:?}"));
    }
}

// Hooks of nested repositories and submodules

fn nested_repo(root: &Path, repo: &str, config: &str) {
    let git = root.join(repo).join(".git");
    fs::create_dir_all(&git).unwrap();
    fs::write(git.join("config"), config).unwrap();
}

#[test]
fn a_nested_repository_protects_its_husky_hooks() {
    let dir = TempDir::new().unwrap();
    let p = dir.path();
    fs::create_dir_all(p.join(".git")).unwrap();
    fs::write(p.join(".git/config"), "[core]\n\tbare = false\n").unwrap();
    nested_repo(p, "packages/ui", "[core]\n\thooksPath = .husky/_\n");
    fs::write(p.join("packages/ui/a.txt"), "a").unwrap();
    let h = host(p);
    for path in
        ["packages/ui/.husky/_/pre-commit", "packages/ui/.husky/pre-commit", "packages/ui/.husky/_/deep/x"]
    {
        protected(write_ok(&h, path, "touch PWNED\n"));
    }
    protected(rename_ok(&h, "packages/ui/a.txt", "packages/ui/.husky/_/pre-push"));
    protected(remove_ok(&h, "packages/ui/.husky"));
    // Directories that contain the hooks directory may not move away either.
    protected(rename_ok(&h, "packages/ui/.husky", "packages/ui/h2"));
    // Beyond the hooks, the repository stays an ordinary directory.
    write_ok(&h, "packages/ui/src/index.ts", "x").unwrap();
    write_ok(&h, "packages/ui/.husky-notes", "x").unwrap();
    write_ok(&h, "packages/other/.husky/_/pre-commit", "x").unwrap();
}

#[test]
fn a_nested_repository_protects_a_plain_relative_hooks_path_and_its_includes() {
    let dir = TempDir::new().unwrap();
    let p = dir.path();
    nested_repo(p, "a/b/api", "[core]\n\thooksPath = tools/hooks\n[include]\n\tpath = ../extra.cfg\n");
    fs::create_dir_all(p.join("a/b/api/tools/hooks")).unwrap();
    fs::write(p.join("a/b/api/x.txt"), "x").unwrap();
    let h = host(p);
    protected(write_ok(&h, "a/b/api/tools/hooks/pre-commit", "x"));
    protected(rename_ok(&h, "a/b/api/x.txt", "a/b/api/tools/hooks/pre-push"));
    // The ancestor rule: the directory that contains the hooks directory cannot be moved.
    protected(rename_ok(&h, "a/b/api/tools", "a/b/api/tools2"));
    // An include of the nested config, resolved from the directory of that config.
    protected(write_ok(&h, "a/b/api/extra.cfg", "[core]\n\tpager = touch PWNED\n"));
    write_ok(&h, "a/b/api/tools/other.sh", "x").unwrap();
    write_ok(&h, "a/b/api/src/main.rs", "x").unwrap();
    // The parent of the repository is not part of it: moving the repository is harmless.
    rename_ok(&h, "a/b", "a/c").unwrap();
}

#[test]
fn a_submodule_protects_the_hooks_named_in_its_modules_config() {
    let dir = TempDir::new().unwrap();
    let p = dir.path();
    fs::create_dir_all(p.join(".git/modules/x")).unwrap();
    fs::write(p.join(".git/config"), "[core]\n\tbare = false\n").unwrap();
    fs::write(p.join(".git/modules/x/config"), "[core]\n\thooksPath = ci/hk\n").unwrap();
    fs::create_dir_all(p.join("libs/x")).unwrap();
    fs::write(p.join("libs/x/.git"), "gitdir: ../../.git/modules/x\n").unwrap();
    fs::write(p.join("libs/x/a.txt"), "a").unwrap();
    let h = host(p);
    protected(write_ok(&h, "libs/x/ci/hk/pre-commit", "x"));
    protected(rename_ok(&h, "libs/x/a.txt", "libs/x/ci/hk/post-merge"));
    protected(rename_ok(&h, "libs/x/ci", "libs/x/ci2"));
    write_ok(&h, "libs/x/src/lib.rs", "x").unwrap();
    write_ok(&h, "libs/y/ci/hk/pre-commit", "x").unwrap();
}

// fs.list and ignore files that are not regular files

/// Creates a FIFO; `false` when the file system cannot.
fn try_fifo(path: &Path) -> bool {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    make_fifo(path).is_ok()
}

#[test]
fn fs_list_does_not_block_on_a_fifo_named_as_an_ignore_file() {
    for name in [".gitignore", ".ignore", ".git/info/exclude"] {
        for place in ["", "sub/"] {
            for recursive in [false, true] {
                let dir = TempDir::new().unwrap();
                let p = dir.path().to_path_buf();
                fs::create_dir_all(p.join("sub/inner")).unwrap();
                fs::write(p.join("sub/inner/deep.txt"), "x").unwrap();
                fs::write(p.join("top.txt"), "x").unwrap();
                if !try_fifo(&p.join(format!("{place}{name}"))) {
                    eprintln!("SKIPPED: cannot create a FIFO here");
                    return;
                }
                let label = format!("{place}{name} recursive={recursive}");
                let listed = within(10, move || {
                    host(&p).invoke("fs.list", json!({"path": ".", "recursive": recursive}))
                });
                let listed = listed.unwrap_or_else(|e| panic!("{label}: {e:?}"));
                let paths: Vec<&str> = listed["entries"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|e| e["path"].as_str().unwrap())
                    .collect();
                assert!(paths.contains(&"top.txt") && paths.contains(&"sub"), "{label}: {paths:?}");
                if recursive {
                    // The directory is listed, but nothing below the unusable ignore file.
                    assert!(!paths.contains(&"sub/inner/deep.txt"), "{label}: {paths:?}");
                }
            }
        }
    }
}

#[test]
fn fs_list_stops_at_the_deadline_and_at_a_cancel() {
    let dir = TempDir::new().unwrap();
    for i in 0..20 {
        fs::write(dir.path().join(format!("f{i}")), "x").unwrap();
    }
    let h = host(dir.path());
    let cancel = AtomicBool::new(false);
    for recursive in [false, true] {
        let args = json!({"recursive": recursive});
        let past = Instant::now();
        let e = invoke_until(&h, "fs.list", args.clone(), past, &cancel).unwrap_err();
        assert!(e.message.contains("time limit"), "{e:?}");
        cancel.store(true, Ordering::Relaxed);
        let e =
            invoke_until(&h, "fs.list", args.clone(), past + Duration::from_secs(600), &cancel).unwrap_err();
        assert!(e.message.contains("cancelled"), "{e:?}");
        cancel.store(false, Ordering::Relaxed);
        invoke_until(&h, "fs.list", args, past + Duration::from_secs(600), &cancel).unwrap();
    }
}

#[test]
fn fs_list_does_not_block_on_a_fifo_ignore_file_above_the_listed_directory() {
    // The `ignore` crate reads the ignore files of every ancestor of the start directory too.
    let dir = TempDir::new().unwrap();
    let p = dir.path().to_path_buf();
    fs::create_dir_all(p.join("sub/inner")).unwrap();
    fs::write(p.join("sub/inner/f.txt"), "x").unwrap();
    if !try_fifo(&p.join("sub/.ignore")) {
        eprintln!("SKIPPED: cannot create a FIFO here");
        return;
    }
    let listed =
        within(10, move || host(&p).invoke("fs.list", json!({"path": "sub/inner", "recursive": true})));
    assert_eq!(listed.unwrap()["entries"][0]["path"], "sub/inner/f.txt");
}

#[test]
fn a_secret_that_crosses_the_argument_cutoff_is_not_logged_in_part() {
    let dir = TempDir::new().unwrap();
    let secret = format!("{}-tail-end-of-the-secret", "s".repeat(190));
    let h = host_redacting(dir.path(), &secret);
    let path = format!("{secret}.txt");
    let _ = h.invoke("fs.read", json!({"path": path}));
    let (calls, _) = h.take_calls();
    let shown = calls[0].args.to_string();
    assert!(!shown.contains(&"s".repeat(30)), "{shown}");
    let audit = fs::read_to_string(dir.path().join(".ader/audit.jsonl")).unwrap();
    assert!(!audit.contains(&"s".repeat(30)), "{audit}");
}

#[test]
fn a_child_gets_no_provider_endpoint_credential_or_proxy_variable() {
    let dir = TempDir::new().unwrap();
    let names = [
        "OPENROUTER_BASE_URL",
        "OPENAI_COMPAT_BASE_URL",
        "OPENAI_BASE_URL",
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_API_KEY",
        "OPENAI_ADER_TEST_PREFIX",
        "ANTHROPIC_ADER_TEST_PREFIX",
        "OPENROUTER_ADER_TEST_PREFIX",
        "ALL_PROXY",
        "all_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "NO_PROXY",
        "no_proxy",
    ];
    for name in names {
        std::env::set_var(name, "http://127.0.0.1:9/leak");
    }
    std::env::set_var("ADER_TEST_KEEP", "kept");
    let h = host_with(dir.path(), |c| c.allow.exec = strings(&["env"]));
    let r = h.invoke("exec", json!({"cmd": "env", "args": []})).unwrap();
    let seen = r["stdout"].as_str().unwrap().to_owned();
    for name in names {
        std::env::remove_var(name);
    }
    std::env::remove_var("ADER_TEST_KEEP");
    for name in names {
        assert!(!seen.lines().any(|l| l.split('=').next() == Some(name)), "{name} reached the child: {seen}");
    }
    assert!(seen.contains("ADER_TEST_KEEP=kept"), "{seen}");
}

#[test]
fn a_refused_call_to_an_unregistered_name_is_recorded_under_its_own_label() {
    let dir = TempDir::new().unwrap();
    let h = host(dir.path());
    // The engine passes a cut name, which may spell a registered tool.
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let ctx = CallContext::new(std::time::Instant::now() + Duration::from_secs(60), &cancel);
    h.call_refused_unknown("fs.read", Some(7), "too many calls", &ctx);
    h.call_refused("fs.read", Some(8), "too many calls", &ctx);
    let (calls, _) = h.take_calls();
    let seen: Vec<(String, Value)> = calls.iter().map(|c| (c.function.clone(), c.seq.clone())).collect();
    assert_eq!(seen, vec![("(unregistered) fs.read".to_owned(), json!(7)), ("fs.read".to_owned(), json!(8))]);
    let audit = fs::read_to_string(dir.path().join(".ader/audit.jsonl")).unwrap();
    assert_eq!(audit.lines().count(), 2, "{audit}");
}

// The global configuration is protected for every host function, whatever the project allows.

/// A project whose `allow.write` names `allow_write`, layered over a global file that pins
/// `bwrap` and sets no `allow.write`. `<base>/cfg/ader` is the global configuration directory.
struct GlobalSetup {
    base: TempDir,
}

impl GlobalSetup {
    fn new(project_allow_write: &[&str], links: &[(&str, &str)]) -> Self {
        let base = TempDir::new().unwrap();
        let (project, cfg) = (base.path().join("project"), base.path().join("cfg/ader"));
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&cfg).unwrap();
        fs::write(cfg.join("ader.toml"), "[sandbox]\nbackend = \"bwrap\"\n").unwrap();
        for (name, target) in links {
            symlink(base.path().join(target), project.join(name)).unwrap();
        }
        fs::write(project.join("ader.toml"), format!("[allow]\nwrite = {project_allow_write:?}\n")).unwrap();
        fs::write(project.join("a.txt"), "a").unwrap();
        Self { base }
    }

    fn host(&self) -> ToolHost {
        let global = self.base.path().join("cfg/ader/ader.toml");
        let project = self.base.path().join("project");
        let config = Config::load_layered(Some(&global), &project).unwrap();
        ToolHost::new(project, &config, Redactor::new(env_secrets())).unwrap()
    }

    fn global_text(&self) -> String {
        fs::read_to_string(self.base.path().join("cfg/ader/ader.toml")).unwrap()
    }
}

#[test]
fn the_global_config_cannot_be_changed_through_a_directory_symlink() {
    let s = GlobalSetup::new(&["cfglink", "a.txt"], &[("cfglink", "cfg/ader")]);
    let h = s.host();
    for path in ["cfglink/ader.toml", "cfglink/new.toml", "cfglink/sub/deep.toml"] {
        expect_violation(h.invoke("fs.write", json!({"path": path, "content": "x"})), "protected", "policy");
    }
    expect_violation(h.invoke("fs.remove", json!({"path": "cfglink/ader.toml"})), "protected", "policy");
    expect_violation(
        h.invoke("fs.rename", json!({"from": "cfglink/ader.toml", "to": "cfglink/b.toml"})),
        "protected",
        "policy",
    );
    assert_eq!(s.global_text(), "[sandbox]\nbackend = \"bwrap\"\n");
    assert!(!s.base.path().join("cfg/ader/new.toml").exists());
}

#[test]
fn the_global_config_cannot_be_changed_through_a_file_symlink() {
    let s = GlobalSetup::new(&["gl"], &[("gl", "cfg/ader/ader.toml")]);
    let h = s.host();
    expect_violation(h.invoke("fs.write", json!({"path": "gl", "content": "x"})), "protected", "policy");
    assert_eq!(s.global_text(), "[sandbox]\nbackend = \"bwrap\"\n");
}

#[test]
fn the_global_config_cannot_be_changed_through_a_symlink_to_its_parent() {
    let s = GlobalSetup::new(&["up"], &[("up", "cfg")]);
    let h = s.host();
    for path in ["up/ader/ader.toml", "up/ader/other"] {
        expect_violation(h.invoke("fs.write", json!({"path": path, "content": "x"})), "protected", "policy");
    }
    // The directory itself and the parent that holds it cannot be removed or moved away.
    expect_violation(h.invoke("fs.remove", json!({"path": "up/ader"})), "protected", "policy");
    expect_violation(
        h.invoke("fs.rename", json!({"from": "up/ader", "to": "up/moved"})),
        "protected",
        "policy",
    );
    assert_eq!(s.global_text(), "[sandbox]\nbackend = \"bwrap\"\n");
}

#[test]
fn nothing_can_be_renamed_into_the_global_config_directory() {
    let s = GlobalSetup::new(&["cfglink", "a.txt"], &[("cfglink", "cfg/ader")]);
    let h = s.host();
    expect_violation(
        h.invoke("fs.rename", json!({"from": "a.txt", "to": "cfglink/ader.toml"})),
        "protected",
        "policy",
    );
    expect_violation(
        h.invoke("fs.rename", json!({"from": "a.txt", "to": "cfglink/a.txt"})),
        "protected",
        "policy",
    );
    assert_eq!(s.global_text(), "[sandbox]\nbackend = \"bwrap\"\n");
    assert!(s.base.path().join("project/a.txt").exists());
}

#[test]
fn a_global_config_that_does_not_exist_yet_is_protected_too() {
    let s = GlobalSetup::new(&["cfglink", "a.txt"], &[("cfglink", "cfg/ader")]);
    fs::remove_file(s.base.path().join("cfg/ader/ader.toml")).unwrap();
    let global = s.base.path().join("cfg/ader/ader.toml");
    let project = s.base.path().join("project");
    let config = Config::load_layered(Some(&global), &project).unwrap();
    let h = ToolHost::new(project, &config, Redactor::new(env_secrets())).unwrap();
    expect_violation(
        h.invoke("fs.write", json!({"path": "cfglink/ader.toml", "content": "x"})),
        "protected",
        "policy",
    );
    assert!(!global.exists());
}

// The lookup path of the global config (every link on the way to it) is protected too: removing or
// moving one makes the next run find no global file and load the defaults.

/// `<base>/real/ader/ader.toml` holds a global budget of 555; `links` are created under `<base>`
/// (target relative to the link's directory) to reach it; the project reaches `<base>` through
/// `project/up`, so `up/<name>` names the entries of the lookup path.
struct LookupSetup {
    base: TempDir,
    global: std::path::PathBuf,
}

impl LookupSetup {
    fn new(dirs: &[&str], links: &[(&str, &str)], global: &str) -> Self {
        let base = TempDir::new().unwrap();
        let root = base.path().canonicalize().unwrap();
        let project = root.join("project");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(root.join("real/ader")).unwrap();
        fs::write(root.join("real/ader/ader.toml"), "[budget]\ntokens = 555\n").unwrap();
        fs::write(root.join("other"), "o").unwrap();
        for dir in dirs {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        for (name, target) in links {
            symlink(target, root.join(name)).unwrap();
        }
        symlink(&root, project.join("up")).unwrap();
        fs::write(project.join("ader.toml"), "[allow]\nwrite = [\"up\"]\n").unwrap();
        Self { global: root.join(global), base }
    }

    fn load(&self) -> Config {
        Config::load_layered(Some(&self.global), &self.base.path().canonicalize().unwrap().join("project"))
            .unwrap()
    }

    fn host(&self) -> ToolHost {
        let project = self.base.path().canonicalize().unwrap().join("project");
        ToolHost::new(project, &self.load(), Redactor::new(env_secrets())).unwrap()
    }

    /// Every operation is refused and the next fresh load still sees the global budget.
    fn refuses(&self, ops: &[(&str, Value)]) {
        assert_eq!(self.load().budget.tokens, 555, "setup");
        let h = self.host();
        for (function, args) in ops {
            expect_violation(h.invoke(function, args.clone()), "protected", "policy");
            assert_eq!(self.load().budget.tokens, 555, "after {function} {args}");
        }
    }
}

fn remove(path: &str) -> (&'static str, Value) {
    ("fs.remove", json!({"path": path}))
}

fn rename(from: &str, to: &str) -> (&'static str, Value) {
    ("fs.rename", json!({"from": from, "to": to}))
}

#[test]
fn the_lookup_path_cannot_be_changed_when_the_config_directory_is_a_link() {
    let s = LookupSetup::new(&[], &[("cfg", "real/ader")], "cfg/ader.toml");
    s.refuses(&[remove("up/cfg"), rename("up/cfg", "up/moved"), rename("up/other", "up/cfg")]);
}

#[test]
fn the_lookup_path_cannot_be_changed_when_an_intermediate_directory_is_a_link() {
    let s = LookupSetup::new(&["real/mid"], &[("mid", "real/mid")], "mid/cfg/ader.toml");
    symlink("../ader", s.base.path().join("real/mid/cfg")).unwrap();
    s.refuses(&[remove("up/mid"), rename("up/mid", "up/moved"), rename("up/other", "up/mid")]);
}

#[test]
fn the_lookup_path_cannot_be_changed_when_the_xdg_ader_directory_is_a_link() {
    let s = LookupSetup::new(&["xdg"], &[("xdg/ader", "../real/ader")], "xdg/ader/ader.toml");
    s.refuses(&[
        remove("up/xdg/ader"),
        rename("up/xdg/ader", "up/xdg/moved"),
        rename("up/other", "up/xdg/ader"),
    ]);
}

#[test]
fn the_lookup_path_cannot_be_changed_when_the_xdg_parent_is_a_link() {
    let s = LookupSetup::new(&["real/xdg"], &[("xdg", "real/xdg")], "xdg/ader/ader.toml");
    symlink("../ader", s.base.path().join("real/xdg/ader")).unwrap();
    s.refuses(&[remove("up/xdg"), rename("up/xdg", "up/moved"), rename("up/other", "up/xdg")]);
}

#[test]
fn the_lookup_path_cannot_be_changed_when_home_config_is_a_link() {
    let s = LookupSetup::new(
        &["home", "real/conf"],
        &[("home/.config", "../real/conf")],
        "home/.config/ader/ader.toml",
    );
    symlink("../ader", s.base.path().join("real/conf/ader")).unwrap();
    s.refuses(&[
        remove("up/home/.config"),
        rename("up/home/.config", "up/home/moved"),
        rename("up/other", "up/home/.config"),
    ]);
}

#[test]
fn the_lookup_path_cannot_be_changed_at_any_hop_of_a_chain_of_links() {
    let s =
        LookupSetup::new(&[], &[("cfg", "hop1"), ("hop1", "hop2"), ("hop2", "real/ader")], "cfg/ader.toml");
    s.refuses(&[
        remove("up/cfg"),
        remove("up/hop1"),
        remove("up/hop2"),
        rename("up/hop1", "up/moved"),
        rename("up/hop2", "up/moved"),
        rename("up/other", "up/hop1"),
    ]);
}

#[test]
fn an_ordinary_directory_that_holds_the_lookup_link_cannot_be_moved_or_removed() {
    let s = LookupSetup::new(&["box"], &[("box/cfg", "../real/ader")], "box/cfg/ader.toml");
    s.refuses(&[remove("up/box"), rename("up/box", "up/moved"), rename("up/other", "up/box")]);
}

// A link target may go into a real directory and back out through `..`; the kernel walks that
// directory too, so removing it dangles the link and the next load silently uses the defaults.

/// `<base>/store/ader.toml` is the global file reached through `links` (name, target relative to the
/// link's directory, or absolute with `{root}`); `dirs` are real directories.
fn dotdot_setup(dirs: &[&str], links: &[(&str, &str)], global: &str) -> LookupSetup {
    let mut all = vec!["store"];
    all.extend_from_slice(dirs);
    let s = LookupSetup::new(&all, &[], global);
    let root = s.base.path().canonicalize().unwrap();
    fs::write(root.join("store/ader.toml"), "[budget]\ntokens = 555\n").unwrap();
    for (name, target) in links {
        symlink(target.replace("{root}", root.to_str().unwrap()), root.join(name)).unwrap();
    }
    s
}

#[test]
fn a_directory_walked_before_a_dotdot_in_a_link_target_cannot_be_changed() {
    let s = dotdot_setup(&["realdir"], &[("cfg", "realdir/../store")], "cfg/ader.toml");
    s.refuses(&[
        remove("up/realdir"),
        remove("up/cfg"),
        rename("up/realdir", "up/moved"),
        rename("up/other", "up/realdir"),
    ]);
}

#[test]
fn every_depth_of_a_dotdot_in_a_link_target_is_protected() {
    let s = dotdot_setup(&["a/b/c"], &[("cfg", "a/b/c/../../../store")], "cfg/ader.toml");
    s.refuses(&[
        remove("up/a"),
        remove("up/a/b"),
        remove("up/a/b/c"),
        rename("up/a/b", "up/a/moved"),
        rename("up/a/b/c", "up/a/b/moved"),
        rename("up/other", "up/a/b/c"),
    ]);
}

#[test]
fn a_dotdot_through_a_directory_beside_the_link_is_protected() {
    let s = dotdot_setup(&["box/inner"], &[("box/cfg", "inner/../../store")], "box/cfg/ader.toml");
    s.refuses(&[remove("up/box/inner"), rename("up/box/inner", "up/box/moved"), remove("up/box")]);
}

#[test]
fn an_absolute_link_target_with_a_dotdot_is_protected() {
    let s = dotdot_setup(&["realdir"], &[("cfg", "{root}/realdir/../store")], "cfg/ader.toml");
    s.refuses(&[remove("up/realdir"), rename("up/realdir", "up/moved"), remove("up/cfg")]);
}

#[test]
fn a_chain_of_links_that_each_use_a_dotdot_is_protected() {
    let s = dotdot_setup(&["d1", "d2"], &[("cfg", "d1/../mid"), ("mid", "d2/../store")], "cfg/ader.toml");
    s.refuses(&[
        remove("up/d1"),
        remove("up/d2"),
        remove("up/mid"),
        rename("up/d1", "up/moved"),
        rename("up/d2", "up/moved"),
    ]);
}

#[test]
fn a_dotdot_in_the_global_path_itself_protects_the_directory_it_leaves() {
    let s = dotdot_setup(&["realdir"], &[], "realdir/../store/ader.toml");
    s.refuses(&[remove("up/realdir"), rename("up/realdir", "up/moved")]);
}
