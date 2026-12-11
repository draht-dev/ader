use std::fs;
use std::os::unix::fs::symlink;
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
    fs::write(dir.path().join("t.txt"), "héllo").unwrap();
    let h = host(dir.path());
    let p = h.invoke("fs.read", json!({"path": "t.txt", "length": 2})).unwrap();
    // "h" is 1 byte, "é" is bytes 1..3: the cut at 2 snaps back to 1.
    assert_eq!(p, json!({"text": "h", "offset": 0, "bytes": 1, "total_bytes": 6, "eof": false}));
    let p = h.invoke("fs.read", json!({"path": "t.txt", "offset": 2})).unwrap();
    assert_eq!(p, json!({"text": "llo", "offset": 3, "bytes": 3, "total_bytes": 6, "eof": true}));
    let p = h.invoke("fs.read", json!({"path": "t.txt", "offset": 99})).unwrap();
    assert_eq!(p, json!({"text": "", "offset": 6, "bytes": 0, "total_bytes": 6, "eof": true}));
    assert_eq!(h.invoke("fs.read", json!({"path": "t.txt"})).unwrap(), json!("héllo"));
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
    let full = fs::read(path).unwrap();
    fs::remove_file(path).unwrap();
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
    assert_eq!(h.invoke("fs.read", json!({"path": "n.txt"})).unwrap(), json!("key [redacted]"));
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
