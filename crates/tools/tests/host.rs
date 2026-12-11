use std::fs;
use std::os::unix::fs::{symlink, MetadataExt};
use std::path::Path;
use std::time::Duration;

use ader_config::Config;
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
        let ctx =
            CallContext { deadline: std::time::Instant::now() + Duration::from_secs(600), cancel: &cancel };
        self.call(function, args, &ctx)
    }
}

fn host_with(dir: &Path, tweak: impl FnOnce(&mut Config)) -> ToolHost {
    let mut config = Config::default();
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
    h.call(function, args, &CallContext { deadline, cancel })
}

fn host_on_path(dir: &Path, search: &str, tweak: impl FnOnce(&mut Config)) -> ToolHost {
    let mut config = Config::default();
    tweak(&mut config);
    ToolHost::with_search_path(dir.to_path_buf(), &config, Redactor::default(), OsStr::new(search)).unwrap()
}

fn host_redacting(dir: &Path, secret: &str) -> ToolHost {
    ToolHost::new(dir.to_path_buf(), &Config::default(), Redactor::new([secret.to_owned()])).unwrap()
}

fn mkfifo(path: &Path) {
    rustix::fs::mknodat(
        rustix::fs::CWD,
        path,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_raw_mode(0o600),
        0,
    )
    .unwrap();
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
    let mut config = Config::default();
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
    fs::write(dir.path().join(".env"), format!("TOKEN={secret}\nnext\n")).unwrap();
    let h = host_redacting(dir.path(), secret);
    // The secret occupies bytes 6..32.
    let a = h.invoke("fs.read", json!({"path": ".env", "offset": 0, "length": 20})).unwrap();
    assert_eq!(
        a,
        json!({"text": "TOKEN=[redacted]", "offset": 0, "bytes": 20, "total_bytes": 38, "eof": false, "redacted": true})
    );
    let b = h.invoke("fs.read", json!({"path": ".env", "offset": 20, "length": 100})).unwrap();
    assert_eq!(
        b,
        json!({"text": "[redacted]\nnext\n", "offset": 20, "bytes": 18, "total_bytes": 38, "eof": true, "redacted": true})
    );
    // Even the single last byte of the secret is hidden.
    let last = h.invoke("fs.read", json!({"path": ".env", "offset": 31, "length": 4})).unwrap();
    assert_eq!(last["text"], "[redacted]\nne");
    assert_eq!(last["redacted"], true);
    // Parts that touch no secret byte are byte-exact and unmarked.
    let before = h.invoke("fs.read", json!({"path": ".env", "offset": 0, "length": 6})).unwrap();
    assert_eq!(before, json!({"text": "TOKEN=", "offset": 0, "bytes": 6, "total_bytes": 38, "eof": false}));
    let after = h.invoke("fs.read", json!({"path": ".env", "offset": 32, "length": 100})).unwrap();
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
fn a_directory_cannot_be_made_to_look_like_a_git_directory() {
    let dir = TempDir::new().unwrap();
    let h = host(dir.path());
    let write = |p: &str| h.invoke("fs.write", json!({"path": p, "content": "x"}));
    // Two of three parts are harmless; the third is refused, in any order.
    write("a/HEAD").unwrap();
    write("a/objects/.keep").unwrap();
    expect_violation(write("a/refs/.keep"), "protected", "policy");
    write("b/refs/heads/main").unwrap();
    write("b/objects/pack/p").unwrap();
    expect_violation(write("b/HEAD"), "protected", "policy");
    // Inside objects/ the grandparent is checked; creating `refs` on the way counts.
    write("c/HEAD").unwrap();
    write("c/refs/x").unwrap();
    expect_violation(write("c/objects/info/y"), "protected", "policy");
    assert!(!dir.path().join("a/refs").exists() && !dir.path().join("c/objects").exists());
    // Renames: a file into place, and a whole directory that already has the layout.
    write("d/HEAD").unwrap();
    write("d/refs/x").unwrap();
    write("stash/o").unwrap();
    expect_violation(
        h.invoke("fs.rename", json!({"from": "stash/o", "to": "d/objects/o"})),
        "protected",
        "policy",
    );
    write("tmp/lib/HEAD").unwrap();
    fs::create_dir_all(dir.path().join("tmp/lib/objects")).unwrap();
    fs::create_dir_all(dir.path().join("tmp/lib/refs")).unwrap();
    expect_violation(
        h.invoke("fs.rename", json!({"from": "tmp/lib", "to": "vendor/lib"})),
        "protected",
        "policy",
    );
    assert!(dir.path().join("tmp/lib/HEAD").exists() && !dir.path().join("vendor").exists());
    // Files that are not part of the triple stay writable.
    write("a/other.txt").unwrap();
}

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
    let mut config = Config::default();
    config.allow.exec = strings(&["sh"]);
    config.hooks.truncate_kb = 1;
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
    // HEAD alone, or commondir alone, is harmless.
    write_ok(&h, "only/HEAD", "x").unwrap();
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
    // A file with one link is still written in place.
    write_ok(&h, "plain", "1").unwrap();
    let before = fs::metadata(dir.path().join("plain")).unwrap().ino();
    write_ok(&h, "plain", "2").unwrap();
    assert_eq!(fs::metadata(dir.path().join("plain")).unwrap().ino(), before);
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
    let files = fs::read_dir(dir.path().join(".ader/tmp")).unwrap().count();
    assert_eq!(files, 1);
    // Output that fits in memory needs no budget.
    let (small, _) = run("echo hi");
    assert_eq!(small["stdout"], "hi\n");
}
